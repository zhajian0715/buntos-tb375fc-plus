// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! TB375FC Tablet UX v2 persistent workflow launcher, zero-polling hot-reload, and sandboxed
//! script runner.
//!
//! - **Dual-Morph Persistent Control**: `EdgePill` (`6×72 px` bezel pill) ↔ `FloatingOrb`
//!   (`44×44 px` draggable orb) ↔ `Hidden` on a transparent `Layer::Overlay` surface whose
//!   Wayland input region covers ONLY the active handle (or the full screen while the radial
//!   workflow fan is open so tapping outside dismisses it).
//! - **Zero-Polling Hot-Reload (`gio::FileMonitor` / `inotify`)**: Watches `~/.config/buntos`
//!   with 0% idle CPU. Validates `tablet-ux.toml` and `tablet-ux.css` before swapping; keeps
//!   the last-good configuration/CSS on error and atomically writes status to
//!   `~/.local/state/buntos/tablet-ux-status.json`.
//! - **Sandboxed Async Script Runner**: Executes preflight-validated scripts from
//!   `~/.config/buntos/actions.d/` asynchronously with a bounded timeout (`1..=60 s`) and
//!   strictly fail-closed when the screen is locked.

use std::{
    cell::{Cell, RefCell},
    fs,
    io::Write,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bunt_keyboard::EdgeSide;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use gtk4_layer_shell::{Edge, Layer, LayerShell};

use crate::{
    clipboard::ClipboardHistory,
    osk::{Osk, Rect},
    tablet_ux_config::{
        HandAnchor, MAX_SCRIPT_TIMEOUT_SEC, PersistentMorph, PrototypePreset, ShortcutItem,
        TabletUxConfig, config_dir, tablet_ux_actions_dir, tablet_ux_config_path,
        tablet_ux_css_path, tablet_ux_status_path,
    },
};

const NAMESPACE: &str = "bunt-tablet-ux";

/// Edge pill touch hit-box dimensions (visual pill inside is 6×72 px).
const PILL_HIT_W: i32 = 18;
const PILL_HIT_H: i32 = 84;
/// Floating orb dimensions.
const ORB_SIZE: i32 = 44;
/// Radial curved 6-sector fan geometry (logical px).
const FAN_INNER_R: f64 = 44.0;
const FAN_OUTER_R: f64 = 132.0;
const FAN_PADDING: f64 = 12.0;
const FAN_SWEEP_DEG: f64 = 170.0;
const FAN_MAX_SECTORS: usize = 6;
const FAN_W: i32 = 200; // (132 + 44 + 2 * 12)
const FAN_H: i32 = 288; // 2 * (132 + 12)
// Three snap rows plus the controls row and footer padding.
const FAN_FOOTER_H: i32 = 156;
const FAN_FOOTER_GAP: i32 = 6;
const FLING_MIN_DIST_PX: f64 = 38.0;
const FLING_MIN_VELOCITY_PX_PER_MS: f64 = 0.80;

/// Quick snap targets for the six pill positions and eight orb positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandleSnapPreset {
    LeftTop,
    CenterTop,
    RightTop,
    LeftMid,
    RightMid,
    LeftBottom,
    CenterBottom,
    RightBottom,
}

impl HandleSnapPreset {
    const GRID: [(Self, i32, i32); 8] = [
        (Self::LeftTop, 0, 0),
        (Self::CenterTop, 1, 0),
        (Self::RightTop, 2, 0),
        (Self::LeftMid, 0, 1),
        (Self::RightMid, 2, 1),
        (Self::LeftBottom, 0, 2),
        (Self::CenterBottom, 1, 2),
        (Self::RightBottom, 2, 2),
    ];

    fn label(self) -> &'static str {
        match self {
            Self::LeftTop => "左上",
            Self::CenterTop => "上中",
            Self::RightTop => "右上",
            Self::LeftMid => "左中",
            Self::RightMid => "右中",
            Self::LeftBottom => "左下",
            Self::CenterBottom => "下中",
            Self::RightBottom => "右下",
        }
    }

    fn target(self) -> (f64, f64) {
        match self {
            Self::LeftTop => (0.04, 0.16),
            Self::CenterTop => (0.50, 0.16),
            Self::RightTop => (0.96, 0.16),
            Self::LeftMid => (0.04, 0.52),
            Self::RightMid => (0.96, 0.52),
            Self::LeftBottom => (0.04, 0.86),
            Self::CenterBottom => (0.50, 0.86),
            Self::RightBottom => (0.96, 0.86),
        }
    }

    fn supports(self, morph: PersistentMorph) -> bool {
        morph == PersistentMorph::FloatingOrb
            || !matches!(self, Self::CenterTop | Self::CenterBottom)
    }

    fn matches(self, morph: PersistentMorph, side: HandAnchor, orb_x: f64, y: f64) -> bool {
        let (target_x, target_y) = self.target();
        let x = match morph {
            PersistentMorph::FloatingOrb => orb_x,
            _ if side == HandAnchor::Left => 0.04,
            _ => 0.96,
        };
        (x - target_x).abs() <= 0.10 && (y - target_y).abs() <= 0.14
    }
}

/// Resolve the final `(side, orb_x_ratio, y_ratio)` after releasing a floating-orb drag.
///
/// - Fast fling (`dist >= 38 px` and `speed >= 0.80 px/ms`) projects straight to the flung
///   perimeter edge/corner so the user can flick the orb across the 12.7" screen in one short stroke.
/// - Normal drag stays where released and snaps horizontally when close to a side.
pub(crate) fn resolve_orb_release_snap(
    raw_x: f64,
    raw_y: f64,
    dx: f64,
    dy: f64,
    elapsed_ms: f64,
) -> (HandAnchor, f64, f64) {
    let clamped_x = raw_x.clamp(0.04, 0.96);
    let clamped_y = raw_y.clamp(0.15, 0.88);
    let dist = dx.hypot(dy);
    let is_fling = elapsed_ms > 0.0
        && elapsed_ms.is_finite()
        && dist.is_finite()
        && dist >= FLING_MIN_DIST_PX
        && (dist / elapsed_ms) >= FLING_MIN_VELOCITY_PX_PER_MS;

    if is_fling {
        let side = if dx.abs() >= dy.abs() * 0.45 {
            if dx < 0.0 {
                HandAnchor::Left
            } else {
                HandAnchor::Right
            }
        } else if clamped_x < 0.5 {
            HandAnchor::Left
        } else {
            HandAnchor::Right
        };
        let snap_x = match side {
            HandAnchor::Left => 0.04,
            HandAnchor::Right => 0.96,
        };
        let snap_y = if dy.abs() >= dx.abs() * 0.55 {
            if dy < 0.0 {
                0.16
            } else {
                0.86
            }
        } else {
            clamped_y
        };
        (side, snap_x, snap_y)
    } else {
        let side = if clamped_x < 0.5 {
            HandAnchor::Left
        } else {
            HandAnchor::Right
        };
        let snap_x = if clamped_x < 0.12 {
            0.04
        } else if clamped_x > 0.88 {
            0.96
        } else {
            clamped_x
        };
        (side, snap_x, clamped_y)
    }
}

/// Resolve vertical fling target for `EdgePill` when flicked rapidly up or down along the bezel.
pub(crate) fn resolve_pill_vertical_release(raw_y: f64, dy: f64, elapsed_ms: f64) -> f64 {
    let clamped_y = raw_y.clamp(0.15, 0.88);
    if elapsed_ms > 0.0
        && elapsed_ms.is_finite()
        && dy.is_finite()
        && dy.abs() >= FLING_MIN_DIST_PX
        && (dy.abs() / elapsed_ms) >= FLING_MIN_VELOCITY_PX_PER_MS
    {
        if dy < 0.0 { 0.16 } else { 0.86 }
    } else {
        clamped_y
    }
}
const FAN_STROKE_OUTER_SLOP: f64 = 28.0;
const FAN_TAP_OUTER_SLOP: f64 = 12.0;
const MARGIN_X: i32 = 10;
const MARGIN_TOP: i32 = 40;
const MARGIN_BOTTOM: i32 = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RadialFanGeometry {
    pub origin_x: i32,
    pub origin_y: i32,
    pub w: i32,
    pub h: i32,
    /// Fan center in screen/canvas coordinates.
    pub center_x: f64,
    pub center_y: f64,
    /// Fan center in `DrawingArea` local coordinates.
    pub local_cx: f64,
    pub local_cy: f64,
    /// Scaled inner/outer radii that always fit within `(w, h)` even on short displays.
    pub inner_r: f64,
    pub outer_r: f64,
    pub side: HandAnchor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RadialHit {
    Center,
    Sector(usize),
    Outside,
}

/// Compute the `(start_rad, end_rad)` Cairo arc angles (`start_rad < end_rad`, clockwise)
/// for sector `idx` (`0..count`), ordered top-to-bottom on both Left and Right hands.
pub(crate) fn sector_angle_bounds(side: HandAnchor, idx: usize, count: usize) -> (f64, f64) {
    let n = count.clamp(1, FAN_MAX_SECTORS) as f64;
    let sweep = FAN_SWEEP_DEG.to_radians();
    let step = sweep / n;
    let i = (idx.min(count.saturating_sub(1))) as f64;
    match side {
        HandAnchor::Left => {
            let top = -(FAN_SWEEP_DEG * 0.5).to_radians();
            let a0 = top + i * step;
            (a0, a0 + step)
        }
        HandAnchor::Right => {
            let top = (180.0 + FAN_SWEEP_DEG * 0.5).to_radians();
            let a1 = top - i * step;
            (a1 - step, a1)
        }
    }
}

/// Compute the curved 6-sector radial fan bounding box and center anchored near `(anchor_side, anchor_y_px)`.
pub(crate) fn compute_radial_fan_geometry(
    screen: (i32, i32),
    anchor_side: HandAnchor,
    anchor_x_px: Option<i32>,
    anchor_y_px: i32,
) -> RadialFanGeometry {
    let (sw, sh) = (screen.0.max(320), screen.1.max(320));
    let w = FAN_W.min((sw - 2 * MARGIN_X).max(160));
    let h = FAN_H.min(sh - MARGIN_TOP - MARGIN_BOTTOM - FAN_FOOTER_H - FAN_FOOTER_GAP);
    // Derive inner/outer radii from available bounds so short displays never clip sectors
    let scale_h = (f64::from(h) - 2.0 * FAN_PADDING) / (2.0 * (FAN_OUTER_R + 4.0));
    let scale_w = (f64::from(w) - 2.0 * FAN_PADDING) / (FAN_OUTER_R + 4.0 + FAN_INNER_R);
    let scale = scale_h.min(scale_w).min(1.0);
    let outer_r = FAN_OUTER_R * scale;
    let inner_r = FAN_INNER_R * scale;
    let (origin_x, local_cx) = match anchor_side {
        HandAnchor::Left => (MARGIN_X, (inner_r + FAN_PADDING).min(f64::from(w) * 0.35)),
        HandAnchor::Right => {
            let ox = (sw - MARGIN_X - w).max(MARGIN_X);
            let lcx = (f64::from(w) - inner_r - FAN_PADDING).max(f64::from(w) * 0.65);
            (ox, lcx)
        }
    };
    let origin_x = anchor_x_px.map_or(origin_x, |x| {
        (x - local_cx.round() as i32).clamp(MARGIN_X, (sw - w - MARGIN_X).max(MARGIN_X))
    });
    let max_y = (sh - h - FAN_FOOTER_H - FAN_FOOTER_GAP - MARGIN_BOTTOM).max(MARGIN_TOP);
    let origin_y = (anchor_y_px - h / 2).clamp(MARGIN_TOP, max_y);
    let local_cy = f64::from(h) * 0.5;
    RadialFanGeometry {
        origin_x,
        origin_y,
        w,
        h,
        center_x: f64::from(origin_x) + local_cx,
        center_y: f64::from(origin_y) + local_cy,
        local_cx,
        local_cy,
        inner_r,
        outer_r,
        side: anchor_side,
    }
}

/// Hit-test a screen/canvas point `(x, y)` against the curved radial fan.
pub(crate) fn hit_test_radial_sector(
    geom: RadialFanGeometry,
    count: usize,
    x: f64,
    y: f64,
    outer_slop: f64,
) -> RadialHit {
    if !x.is_finite() || !y.is_finite() {
        return RadialHit::Outside;
    }
    let dx = x - geom.center_x;
    let dy = y - geom.center_y;
    let dist = dx.hypot(dy);
    if dist < geom.inner_r {
        return RadialHit::Center;
    }
    let n = count.min(FAN_MAX_SECTORS);
    if n == 0 || dist > geom.outer_r + outer_slop.max(0.0) {
        return RadialHit::Outside;
    }
    let angle = dy.atan2(dx);
    let sweep = FAN_SWEEP_DEG.to_radians();
    let rel = match geom.side {
        HandAnchor::Left => angle - (-(FAN_SWEEP_DEG * 0.5).to_radians()),
        HandAnchor::Right => {
            let norm = if angle < 0.0 {
                angle + std::f64::consts::TAU
            } else {
                angle
            };
            (180.0 + FAN_SWEEP_DEG * 0.5).to_radians() - norm
        }
    };
    if rel < 0.0 || rel > sweep {
        return RadialHit::Outside;
    }
    let idx = ((rel / sweep) * (n as f64)).floor() as usize;
    RadialHit::Sector(idx.min(n - 1))
}

fn rect_contains(r: Rect, x: f64, y: f64) -> bool {
    x >= f64::from(r.x)
        && x <= f64::from(r.x + r.w)
        && y >= f64::from(r.y)
        && y <= f64::from(r.y + r.h)
}

const RELOAD_DEBOUNCE_MS: u64 = 150;
const SAVE_DEBOUNCE_MS: u64 = 320;
const EDGE_PULL_OPEN_PX: f64 = 44.0;
const DRAG_SLOP_PX: f64 = 10.0;
const MAX_CONCURRENT_SCRIPTS: usize = 4;
const SIGKILL_NUM: i32 = 9;

static ACTIVE_SCRIPTS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" {
    fn geteuid() -> u32;
    fn kill(pid: i32, sig: i32) -> i32;
}

fn current_euid() -> u32 {
    // SAFETY: POSIX `geteuid()` has no preconditions and always returns the process effective UID.
    unsafe { geteuid() }
}

struct ActiveScriptGuard;
impl Drop for ActiveScriptGuard {
    fn drop(&mut self) {
        ACTIVE_SCRIPTS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Compute the persistent handle rect (EdgePill or FloatingOrb) on a screen of `(sw, sh)`.
pub(crate) fn compute_handle_rect(
    screen: (i32, i32),
    morph: PersistentMorph,
    side: HandAnchor,
    y_ratio: f64,
    orb_x_ratio: f64,
) -> Option<Rect> {
    let (sw, sh) = (screen.0.max(320), screen.1.max(320));
    let yr = y_ratio.clamp(0.15, 0.88);
    match morph {
        PersistentMorph::Hidden => None,
        PersistentMorph::EdgePill => {
            let avail_y = (sh - PILL_HIT_H - MARGIN_TOP - MARGIN_BOTTOM).max(0);
            let y = MARGIN_TOP + (f64::from(avail_y) * yr).round() as i32;
            let x = match side {
                HandAnchor::Left => 0,
                HandAnchor::Right => (sw - PILL_HIT_W).max(0),
            };
            Some(Rect {
                x,
                y,
                w: PILL_HIT_W,
                h: PILL_HIT_H,
            })
        }
        PersistentMorph::FloatingOrb => {
            let avail_x = (sw - ORB_SIZE - 2 * MARGIN_X).max(0);
            let avail_y = (sh - ORB_SIZE - MARGIN_TOP - MARGIN_BOTTOM).max(0);
            let x = MARGIN_X + (f64::from(avail_x) * orb_x_ratio.clamp(0.04, 0.96)).round() as i32;
            let y = MARGIN_TOP + (f64::from(avail_y) * yr).round() as i32;
            Some(Rect {
                x,
                y,
                w: ORB_SIZE,
                h: ORB_SIZE,
            })
        }
    }
}

/// Compute the radial workflow fan bounding rect anchored near `(anchor_side, anchor_y_px)`.
#[cfg(test)]
pub(crate) fn compute_radial_rect(
    screen: (i32, i32),
    anchor_side: HandAnchor,
    anchor_y_px: i32,
) -> Rect {
    let g = compute_radial_fan_geometry(screen, anchor_side, None, anchor_y_px);
    Rect {
        x: g.origin_x,
        y: g.origin_y,
        w: g.w,
        h: g.h,
    }
}

/// Validate a script inside `actions_dir` before execution:
/// - plain basename (`[A-Za-z0-9._-]`, non-empty, no leading `.`, no `/` or `..`)
/// - must exist and be a regular file (rejects symlinks to prevent directory escape)
/// - owned by `expected_uid`, executable by owner (`0o100`), not group/world writable (`0o022`)
pub(crate) fn validate_action_script(
    actions_dir: &Path,
    name: &str,
    expected_uid: u32,
) -> Result<PathBuf, String> {
    if name.is_empty() || name.len() > 128 {
        return Err("脚本名称长度非法".to_string());
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("非法脚本名称: {name}"));
    }
    let dir_meta = fs::symlink_metadata(actions_dir)
        .map_err(|e| format!("无法访问 actions.d 目录 {}: {e}", actions_dir.display()))?;
    if !dir_meta.file_type().is_dir() {
        return Err(format!(
            "actions.d 必须是普通目录（禁止符号链接）: {}",
            actions_dir.display()
        ));
    }
    if dir_meta.uid() != expected_uid {
        return Err(format!(
            "actions.d 所有者 UID ({}) 与当前用户 ({expected_uid}) 不匹配",
            dir_meta.uid()
        ));
    }
    if dir_meta.mode() & 0o022 != 0 {
        return Err(format!(
            "actions.d 目录权限过宽（禁止组/其他用户可写）: {:o}",
            dir_meta.mode() & 0o777
        ));
    }
    let path = actions_dir.join(name);
    let meta = fs::symlink_metadata(&path)
        .map_err(|e| format!("无法访问脚本 {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("脚本必须是普通文件（禁止符号链接）: {}", path.display()));
    }
    if meta.uid() != expected_uid {
        return Err(format!(
            "脚本所有者 UID ({}) 与当前用户 ({expected_uid}) 不匹配",
            meta.uid()
        ));
    }
    let mode = meta.mode();
    if mode & 0o100 == 0 {
        return Err(format!("脚本缺少所有者可执行权限: {}", path.display()));
    }
    if mode & 0o022 != 0 {
        return Err(format!(
            "脚本权限过宽（禁止组/其他用户可写）: {:o}",
            mode & 0o777
        ));
    }
    Ok(path)
}

fn spawn_action_script(name: String, timeout_sec: u32) {
    let Some(actions_dir) = tablet_ux_actions_dir() else {
        return;
    };
    let uid = current_euid();
    let path = match validate_action_script(&actions_dir, &name, uid) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("bunt-shell: blocked tablet-ux script '{name}': {err}");
            return;
        }
    };
    let prev = ACTIVE_SCRIPTS.fetch_add(1, Ordering::AcqRel);
    if prev >= MAX_CONCURRENT_SCRIPTS {
        ACTIVE_SCRIPTS.fetch_sub(1, Ordering::AcqRel);
        eprintln!(
            "bunt-shell: script concurrency cap ({MAX_CONCURRENT_SCRIPTS}) reached; skipping '{name}'"
        );
        return;
    }
    let timeout = Duration::from_secs(u64::from(timeout_sec.clamp(1, MAX_SCRIPT_TIMEOUT_SEC)));
    std::thread::spawn(move || {
        let _guard = ActiveScriptGuard;
        let mut cmd = Command::new(&path);
        cmd.current_dir(&actions_dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        for key in [
            "PATH",
            "HOME",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "WAYLAND_DISPLAY",
            "DISPLAY",
            "LANG",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                eprintln!("bunt-shell: failed to spawn script {}: {err}", path.display());
                return;
            }
        };
        struct ProcessGroupGuard(i32);
        impl Drop for ProcessGroupGuard {
            fn drop(&mut self) {
                if self.0 > 1 {
                    // SAFETY: `self.0` is the child's own process group created via `process_group(0)`.
                    unsafe { kill(-self.0, SIGKILL_NUM) };
                }
            }
        }
        let _pgid_guard = ProcessGroupGuard(child.id() as i32);
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        eprintln!(
                            "bunt-shell: script {} timed out after {}s; killing process group",
                            path.display(),
                            timeout.as_secs()
                        );
                        drop(_pgid_guard);
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    eprintln!("bunt-shell: wait error for {}: {err}", path.display());
                    return;
                }
            }
        }
    });
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReloadStatus {
    pub ok: bool,
    pub updated_epoch_sec: u64,
    pub toml_error: Option<String>,
    pub css_error: Option<String>,
    pub active_prototype: String,
    pub active_morph: String,
    pub profiles_count: usize,
    pub radial_count: usize,
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_opt_str(v: Option<&str>) -> String {
    match v {
        Some(s) => json_escape(s),
        None => "null".to_string(),
    }
}

impl ReloadStatus {
    pub(crate) fn to_json(&self) -> String {
        format!(
            "{{\n  \"ok\": {},\n  \"updated_epoch_sec\": {},\n  \"toml_error\": {},\n  \"css_error\": {},\n  \"active_prototype\": {},\n  \"active_morph\": {},\n  \"profiles_count\": {},\n  \"radial_count\": {}\n}}\n",
            self.ok,
            self.updated_epoch_sec,
            json_opt_str(self.toml_error.as_deref()),
            json_opt_str(self.css_error.as_deref()),
            json_escape(&self.active_prototype),
            json_escape(&self.active_morph),
            self.profiles_count,
            self.radial_count,
        )
    }
}

fn write_status_atomic(path: &Path, status: &ReloadStatus) -> std::io::Result<()> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = status.to_json();
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(payload.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn prototype_name(p: PrototypePreset) -> &'static str {
    match p {
        PrototypePreset::ProtoB => "proto_b",
        PrototypePreset::ProtoA => "proto_a",
        PrototypePreset::ProtoC => "proto_c",
        PrototypePreset::Docked => "docked",
    }
}

fn morph_name(m: PersistentMorph) -> &'static str {
    match m {
        PersistentMorph::EdgePill => "edge_pill",
        PersistentMorph::FloatingOrb => "floating_orb",
        PersistentMorph::Hidden => "hidden",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GestureMode {
    None,
    PillHandle,
    OrbHandle,
    RadialStroke,
    RadialTap,
}

struct RadialUi {
    fan_host: gtk::Fixed,
    fan_area: gtk::DrawingArea,
    sector_labels: [gtk::Label; FAN_MAX_SECTORS],
    hub_label: gtk::Label,
    footer: gtk::Box,
    snap_btns: [(HandleSnapPreset, gtk::Button); 8],
    side_swap_btn: gtk::Button,
    overflow_box: gtk::Box,
    morph_btn: gtk::Button,
    close_btn: gtk::Button,
}

struct Inner {
    window: gtk::ApplicationWindow,
    canvas: gtk::Fixed,
    pill_hit: gtk::Box,
    orb_btn: gtk::Box,
    radial_ui: RadialUi,
    osk: Option<Osk>,
    clipboard: ClipboardHistory,
    cfg: RefCell<TabletUxConfig>,
    radial_open: Cell<bool>,
    radial_tap_mode: Cell<bool>,
    radial_anchor: Cell<(HandAnchor, Option<i32>, i32)>,
    fan_geom: Cell<Option<RadialFanGeometry>>,
    hovered_sector: Cell<Option<usize>>,
    frozen_items: RefCell<Vec<ShortcutItem>>,
    frozen_side: Cell<HandAnchor>,
    gesture_mode: Cell<GestureMode>,
    active_sequence: RefCell<Option<gdk::EventSequence>>,
    stroke_moved: Cell<bool>,
    pending_reload_sync: Cell<bool>,
    handle_rect: Cell<Option<Rect>>,
    radial_rect: Cell<Option<Rect>>,
    footer_rect: Cell<Option<Rect>>,
    drag_origin: Cell<(f64, f64)>,
    drag_start_px: Cell<(f64, f64)>,
    drag_begin_at: Cell<Option<Instant>>,
    drag_moved: Cell<bool>,
    hold_timer: RefCell<Option<glib::SourceId>>,
    reload_timer: RefCell<Option<glib::SourceId>>,
    save_dirty: Cell<bool>,
    save_timer: RefCell<Option<glib::SourceId>>,
    monitor: RefCell<Option<gio::FileMonitor>>,
    monitor_signals: RefCell<Option<(glib::WeakRef<gdk::Monitor>, Vec<glib::SignalHandlerId>)>>,
    monitors_list_signal: RefCell<Option<(glib::WeakRef<gio::ListModel>, glib::SignalHandlerId)>>,
    css_provider: RefCell<Option<gtk::CssProvider>>,
    last_toml_error: RefCell<Option<String>>,
    last_css_error: RefCell<Option<String>>,
}

#[derive(Clone)]
pub struct TabletUx(Rc<Inner>);

impl TabletUx {
    pub fn start(
        app: &gtk::Application,
        osk: Option<&Osk>,
        clipboard: &ClipboardHistory,
    ) -> Self {
        let cfg = TabletUxConfig::load();

        let canvas = gtk::Fixed::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);

        // Edge Pill visual handle (single GestureDrag lives on stable `canvas`)
        let pill_hit = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(PILL_HIT_W)
            .height_request(PILL_HIT_H)
            .can_target(false)
            .css_classes(["tablet-ux-pill-hit"])
            .build();
        let pill_bar = gtk::Box::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(6)
            .height_request(72)
            .can_target(false)
            .css_classes(["tablet-ux-pill"])
            .build();
        pill_hit.append(&pill_bar);
        canvas.put(&pill_hit, 0.0, 0.0);

        // Draggable Floating Orb (44×44 px, single GestureDrag lives on stable `canvas`)
        let orb_btn = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(ORB_SIZE)
            .height_request(ORB_SIZE)
            .can_target(false)
            .css_classes(["tablet-ux-orb"])
            .visible(false)
            .build();
        let orb_label = gtk::Label::builder()
            .label("✦")
            .hexpand(true)
            .vexpand(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .can_target(false)
            .build();
        orb_btn.append(&orb_label);
        canvas.put(&orb_btn, 0.0, 0.0);

        let radial_ui = build_radial_ui();
        canvas.put(&radial_ui.fan_host, 0.0, 0.0);
        canvas.put(&radial_ui.footer, 0.0, 0.0);

        let window = crate::layer_window(app, NAMESPACE);
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
            window.set_margin(edge, 0);
        }
        window.set_child(Some(&canvas));
        // Keep the full drag canvas, but only sample behind its visible
        // controls (pill/orb, radial fan and placement buttons).
        crate::blur_region::clip_blur_to_child(&window);
        crate::blur_region::set_blur_widgets(&window, [canvas.clone().upcast()]);

        let initial_items = cfg.persistent.radial_items.clone();
        let initial_side = cfg.persistent.side;
        let ux = Self(Rc::new(Inner {
            window,
            canvas,
            pill_hit,
            orb_btn,
            radial_ui,
            osk: osk.cloned(),
            clipboard: clipboard.clone(),
            cfg: RefCell::new(cfg),
            radial_open: Cell::new(false),
            radial_tap_mode: Cell::new(false),
            radial_anchor: Cell::new((initial_side, None, 560)),
            fan_geom: Cell::new(None),
            hovered_sector: Cell::new(None),
            frozen_items: RefCell::new(initial_items),
            frozen_side: Cell::new(initial_side),
            gesture_mode: Cell::new(GestureMode::None),
            active_sequence: RefCell::new(None),
            stroke_moved: Cell::new(false),
            pending_reload_sync: Cell::new(false),
            handle_rect: Cell::new(None),
            radial_rect: Cell::new(None),
            footer_rect: Cell::new(None),
            drag_origin: Cell::new((0.0, 0.0)),
            drag_start_px: Cell::new((0.0, 0.0)),
            drag_begin_at: Cell::new(None),
            drag_moved: Cell::new(false),
            hold_timer: RefCell::default(),
            reload_timer: RefCell::default(),
            save_dirty: Cell::new(false),
            save_timer: RefCell::default(),
            monitor: RefCell::default(),
            monitor_signals: RefCell::default(),
            monitors_list_signal: RefCell::default(),
            css_provider: RefCell::default(),
            last_toml_error: RefCell::default(),
            last_css_error: RefCell::default(),
        }));

        ux.wire_fan_drawing();
        ux.wire_gestures();
        ux.wire_osk_hooks();
        ux.wire_lock_screen_guard();
        ux.wire_realize_and_monitor();
        ux.rebuild_radial_items();
        ux.apply_css_if_present();
        ux.write_status();
        ux.setup_file_monitor();
        ux.sync_layout();
        ux
    }

    pub fn window(&self) -> &gtk::ApplicationWindow {
        &self.0.window
    }

    fn wire_osk_hooks(&self) {
        let Some(osk) = self.0.osk.as_ref() else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        osk.connect_edge_radial(move |side, y_px| {
            if let Some(inner) = weak.upgrade() {
                let hand = match side {
                    EdgeSide::Left => HandAnchor::Left,
                    EdgeSide::Right => HandAnchor::Right,
                };
                TabletUx(inner).open_radial_at(hand, y_px);
            }
        });
        let clipboard = self.0.clipboard.clone();
        osk.connect_script_action(move |name, timeout_sec| {
            // Defense-in-depth fail-closed lock-screen check
            if clipboard.action_locked() {
                return;
            }
            spawn_action_script(name, timeout_sec);
        });
    }

    fn wire_lock_screen_guard(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.clipboard.subscribe(move || {
            if let Some(inner) = weak.upgrade() {
                let ux = TabletUx(inner);
                if ux.0.clipboard.action_locked() && ux.0.radial_open.get() {
                    ux.close_radial();
                }
                ux.sync_layout();
            }
        });
    }

    fn clear_monitor_signals(&self) {
        if let Some((prev_mon, ids)) = self.0.monitor_signals.borrow_mut().take()
            && let Some(prev) = prev_mon.upgrade()
        {
            for id in ids {
                prev.disconnect(id);
            }
        }
    }

    fn clear_monitors_list_signal(&self) {
        if let Some((prev_list, id)) = self.0.monitors_list_signal.borrow_mut().take()
            && let Some(list) = prev_list.upgrade()
        {
            list.disconnect(id);
        }
    }

    fn track_monitor_geometry(&self, monitor: &gdk::Monitor) {
        self.clear_monitor_signals();
        let weak_geom = Rc::downgrade(&self.0);
        let id_geom = monitor.connect_geometry_notify(move |_| {
            if let Some(inner) = weak_geom.upgrade() {
                let ux = TabletUx(inner);
                ux.cancel_active_gesture();
                ux.sync_layout();
            }
        });
        let weak_w = Rc::downgrade(&self.0);
        let id_w = monitor.connect_width_mm_notify(move |_| {
            if let Some(inner) = weak_w.upgrade() {
                let ux = TabletUx(inner);
                ux.cancel_active_gesture();
                ux.sync_layout();
            }
        });
        let weak_h = Rc::downgrade(&self.0);
        let id_h = monitor.connect_height_mm_notify(move |_| {
            if let Some(inner) = weak_h.upgrade() {
                let ux = TabletUx(inner);
                ux.cancel_active_gesture();
                ux.sync_layout();
            }
        });
        self.0
            .monitor_signals
            .replace(Some((monitor.downgrade(), vec![id_geom, id_w, id_h])));
    }

    fn reconcile_active_monitor(&self) {
        let display = WidgetExt::display(&self.0.window);
        let active = self
            .0
            .window
            .surface()
            .and_then(|s| display.monitor_at_surface(&s))
            .or_else(|| display.monitors().item(0).and_downcast::<gdk::Monitor>());
        if let Some(monitor) = active {
            self.track_monitor_geometry(&monitor);
        } else {
            self.clear_monitor_signals();
        }
    }

    fn wire_realize_and_monitor(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.window.connect_realize(move |window| {
            let Some(surface) = window.surface() else {
                return;
            };
            let display = WidgetExt::display(window);
            if let Some(inner) = weak.upgrade() {
                let ux = TabletUx(inner);
                ux.reconcile_active_monitor();
                ux.clear_monitors_list_signal();
                let monitors = display.monitors();
                let weak_hotplug = weak.clone();
                let id_hotplug = monitors.connect_items_changed(move |_, _, _, _| {
                    if let Some(inner) = weak_hotplug.upgrade() {
                        let ux = TabletUx(inner);
                        ux.cancel_active_gesture();
                        ux.reconcile_active_monitor();
                        ux.sync_layout();
                    }
                });
                ux.0
                    .monitors_list_signal
                    .replace(Some((monitors.downgrade(), id_hotplug)));
            }
            let weak_scale = weak.clone();
            surface.connect_scale_notify(move |_| {
                if let Some(inner) = weak_scale.upgrade() {
                    let ux = TabletUx(inner);
                    ux.cancel_active_gesture();
                    ux.sync_layout();
                }
            });
            let weak_enter = weak.clone();
            surface.connect_enter_monitor(move |_, monitor| {
                if let Some(inner) = weak_enter.upgrade() {
                    let ux = TabletUx(inner);
                    ux.cancel_active_gesture();
                    ux.track_monitor_geometry(monitor);
                    ux.sync_layout();
                }
            });
            let weak_leave = weak.clone();
            surface.connect_leave_monitor(move |_, _| {
                if let Some(inner) = weak_leave.upgrade() {
                    let ux = TabletUx(inner);
                    ux.cancel_active_gesture();
                    ux.reconcile_active_monitor();
                    ux.sync_layout();
                }
            });
            let weak_layout = weak.clone();
            surface.connect_layout(move |_, _, _| {
                if let Some(inner) = weak_layout.upgrade() {
                    TabletUx(inner).apply_input_region();
                }
            });
        });
        let weak_unr = Rc::downgrade(&self.0);
        self.0.window.connect_unrealize(move |_| {
            if let Some(inner) = weak_unr.upgrade() {
                let ux = TabletUx(inner);
                ux.clear_monitor_signals();
                ux.clear_monitors_list_signal();
            }
        });
    }

    fn wire_fan_drawing(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.radial_ui.fan_area.set_draw_func(move |_, cr, _w, _h| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let Some(geom) = inner.fan_geom.get() else {
                return;
            };
            let count = inner.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
            if count == 0 {
                return;
            }
            let hovered = inner.hovered_sector.get();
            let cx = geom.local_cx;
            let cy = geom.local_cy;
            let gap = 0.022_f64;

            for i in 0..count {
                let (a0, a1) = sector_angle_bounds(geom.side, i, count);
                let s0 = a0 + gap * 0.5;
                let s1 = (a1 - gap * 0.5).max(s0 + 0.02);
                let is_hot = hovered == Some(i);
                let outer_r = if is_hot { geom.outer_r + 3.0 } else { geom.outer_r };

                cr.new_path();
                cr.arc(cx, cy, outer_r, s0, s1);
                cr.arc_negative(cx, cy, geom.inner_r + 3.0, s1, s0);
                cr.close_path();

                if is_hot {
                    cr.set_source_rgba(0.18, 0.52, 0.98, 0.94);
                } else {
                    cr.set_source_rgba(0.10, 0.12, 0.16, 0.88);
                }
                let _ = cr.fill_preserve();

                if is_hot {
                    cr.set_source_rgba(0.75, 0.89, 1.0, 0.85);
                    cr.set_line_width(1.6);
                } else {
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.18);
                    cr.set_line_width(1.0);
                }
                let _ = cr.stroke();
            }

            // Center hub circle
            cr.new_path();
            cr.arc(cx, cy, (geom.inner_r - 4.0).max(16.0), 0.0, std::f64::consts::TAU);
            cr.set_source_rgba(0.08, 0.10, 0.14, 0.93);
            let _ = cr.fill_preserve();
            if hovered.is_some() {
                cr.set_source_rgba(0.32, 0.65, 1.0, 0.92);
                cr.set_line_width(2.0);
            } else {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.28);
                cr.set_line_width(1.2);
            }
            let _ = cr.stroke();
        });
    }

    fn wire_gestures(&self) {
        // Single GestureDrag on stable `canvas` so hiding handle via opacity never cancels the stroke
        let drag = gtk::GestureDrag::new();

        let weak_begin = Rc::downgrade(&self.0);
        drag.connect_drag_begin(move |gesture, start_x, start_y| {
            let Some(inner) = weak_begin.upgrade() else {
                return;
            };
            let ux = TabletUx(inner);
            ux.cancel_hold_timer();
            if ux.0.clipboard.action_locked() {
                ux.0.gesture_mode.set(GestureMode::None);
                ux.0.active_sequence.replace(None);
                return;
            }
            let seq = gesture.current_sequence();
            let fresh_press = gesture
                .last_event(seq.as_ref())
                .is_some_and(|ev| is_fresh_press_event(ev.event_type()));
            if !fresh_press {
                // Reject GTK4 TouchUpdate/MotionNotify re-recognition of a surviving finger
                // after an earlier second-finger recognition break.
                ux.0.gesture_mode.set(GestureMode::None);
                ux.0.active_sequence.replace(None);
                return;
            }
            ux.0.active_sequence.replace(seq);
            ux.0.drag_start_px.set((start_x, start_y));
            ux.0.drag_begin_at.set(Some(Instant::now()));
            ux.0.drag_moved.set(false);
            ux.0.stroke_moved.set(false);

            if ux.0.radial_open.get() {
                // Route clicks on actual Tap Mode footer widgets directly to GTK buttons
                if ux.0.radial_tap_mode.get() {
                    let footer_widget = ux.0.radial_ui.footer.clone().upcast::<gtk::Widget>();
                    let hit_footer = ux
                        .0
                        .canvas
                        .pick(start_x, start_y, gtk::PickFlags::DEFAULT)
                        .is_some_and(|w| w == footer_widget || w.is_ancestor(&footer_widget))
                        || ux
                            .0
                            .footer_rect
                            .get()
                            .is_some_and(|fr| rect_contains(fr, start_x, start_y));
                    if hit_footer {
                        ux.0.gesture_mode.set(GestureMode::None);
                        ux.0.active_sequence.replace(None);
                        return;
                    }
                }
                if let Some(geom) = ux.0.fan_geom.get() {
                    let count = ux.0.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
                    match hit_test_radial_sector(geom, count, start_x, start_y, FAN_TAP_OUTER_SLOP) {
                        RadialHit::Sector(idx) => {
                            ux.0.gesture_mode.set(GestureMode::RadialTap);
                            ux.set_hovered_sector(Some(idx));
                        }
                        RadialHit::Center => {
                            ux.0.gesture_mode.set(GestureMode::RadialTap);
                            ux.set_hovered_sector(None);
                        }
                        RadialHit::Outside => {
                            ux.0.gesture_mode.set(GestureMode::None);
                            ux.0.active_sequence.replace(None);
                            ux.close_radial();
                        }
                    }
                } else {
                    ux.0.gesture_mode.set(GestureMode::None);
                    ux.0.active_sequence.replace(None);
                    ux.close_radial();
                }
                return;
            }

            let Some(hr) = ux.0.handle_rect.get() else {
                ux.0.gesture_mode.set(GestureMode::None);
                ux.0.active_sequence.replace(None);
                return;
            };
            if !rect_contains(hr, start_x, start_y) {
                ux.0.gesture_mode.set(GestureMode::None);
                ux.0.active_sequence.replace(None);
                return;
            }

            let (morph, side, ox, oy, hold_ms, items) = {
                let cfg = ux.0.cfg.borrow();
                (
                    cfg.persistent.morph,
                    cfg.persistent.side,
                    cfg.persistent.orb_x_ratio,
                    cfg.persistent.y_ratio,
                    u64::from(cfg.persistent.hold_ms),
                    cfg.persistent.radial_items.clone(),
                )
            };
            ux.0.drag_origin.set((ox, oy));
            ux.0.frozen_side.set(side);
            ux.0.frozen_items.replace(items);
            ux.0.gesture_mode.set(match morph {
                PersistentMorph::FloatingOrb => GestureMode::OrbHandle,
                PersistentMorph::EdgePill => GestureMode::PillHandle,
                PersistentMorph::Hidden => GestureMode::None,
            });
            if ux.0.gesture_mode.get() == GestureMode::None {
                ux.0.active_sequence.replace(None);
                return;
            }

            let weak_hold = Rc::downgrade(&ux.0);
            let timer = glib::timeout_add_local_once(Duration::from_millis(hold_ms), move || {
                if let Some(inner) = weak_hold.upgrade() {
                    inner.hold_timer.borrow_mut().take();
                    if !inner.drag_moved.get()
                        && !inner.clipboard.action_locked()
                        && matches!(
                            inner.gesture_mode.get(),
                            GestureMode::PillHandle | GestureMode::OrbHandle
                        )
                    {
                        let ux = TabletUx(inner);
                        ux.enter_one_stroke_radial(start_y.round() as i32, false);
                    }
                }
            });
            ux.0.hold_timer.replace(Some(timer));
        });

        let weak_upd = Rc::downgrade(&self.0);
        drag.connect_drag_update(move |_, dx, dy| {
            let Some(inner) = weak_upd.upgrade() else {
                return;
            };
            let ux = TabletUx(inner);
            if ux.0.clipboard.action_locked() || !dx.is_finite() || !dy.is_finite() {
                return;
            }
            let (sx, sy) = ux.0.drag_start_px.get();
            let (cur_x, cur_y) = (sx + dx, sy + dy);

            match ux.0.gesture_mode.get() {
                GestureMode::None => {}
                GestureMode::RadialStroke => {
                    if dx.hypot(dy) >= DRAG_SLOP_PX {
                        ux.0.stroke_moved.set(true);
                    }
                    if !ux.0.stroke_moved.get() {
                        return;
                    }
                    if let Some(geom) = ux.0.fan_geom.get() {
                        let count = ux.0.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
                        let hit = hit_test_radial_sector(
                            geom,
                            count,
                            cur_x,
                            cur_y,
                            FAN_STROKE_OUTER_SLOP,
                        );
                        ux.set_hovered_sector(match hit {
                            RadialHit::Sector(idx) => Some(idx),
                            _ => None,
                        });
                    }
                }
                GestureMode::RadialTap => {
                    if let Some(geom) = ux.0.fan_geom.get() {
                        let count = ux.0.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
                        let hit = hit_test_radial_sector(
                            geom,
                            count,
                            cur_x,
                            cur_y,
                            FAN_TAP_OUTER_SLOP,
                        );
                        ux.set_hovered_sector(match hit {
                            RadialHit::Sector(idx) => Some(idx),
                            _ => None,
                        });
                    }
                }
                GestureMode::OrbHandle => {
                    if dx.hypot(dy) < DRAG_SLOP_PX {
                        return;
                    }
                    ux.0.drag_moved.set(true);
                    ux.cancel_hold_timer();
                    let (sw, sh) = monitor_size(&ux.0.window).unwrap_or((1472, 920));
                    let (start_x, start_y) = ux.0.drag_origin.get();
                    let avail_x = f64::from((sw - ORB_SIZE - 2 * MARGIN_X).max(1));
                    let avail_y = f64::from((sh - ORB_SIZE - MARGIN_TOP - MARGIN_BOTTOM).max(1));
                    let next_x = (start_x + dx / avail_x).clamp(0.04, 0.96);
                    let next_y = (start_y + dy / avail_y).clamp(0.15, 0.88);
                    {
                        let mut cfg = ux.0.cfg.borrow_mut();
                        cfg.persistent.orb_x_ratio = next_x;
                        cfg.persistent.y_ratio = next_y;
                    }
                    ux.sync_layout();
                    ux.schedule_save();
                }
                GestureMode::PillHandle => {
                    if dx.hypot(dy) < DRAG_SLOP_PX {
                        return;
                    }
                    ux.0.drag_moved.set(true);
                    ux.cancel_hold_timer();
                    let side = ux.0.frozen_side.get();
                    let inward = match side {
                        HandAnchor::Left => dx,
                        HandAnchor::Right => -dx,
                    };
                    if inward >= EDGE_PULL_OPEN_PX {
                        ux.enter_one_stroke_radial(sy.round() as i32, true);
                        if let Some(geom) = ux.0.fan_geom.get() {
                            let count = ux.0.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
                            let hit = hit_test_radial_sector(
                                geom,
                                count,
                                cur_x,
                                cur_y,
                                FAN_STROKE_OUTER_SLOP,
                            );
                            ux.set_hovered_sector(match hit {
                                RadialHit::Sector(idx) => Some(idx),
                                _ => None,
                            });
                        }
                        return;
                    }
                    let (_sw, sh) = monitor_size(&ux.0.window).unwrap_or((1472, 920));
                    let (_start_x, start_y) = ux.0.drag_origin.get();
                    let avail_y = f64::from((sh - PILL_HIT_H - MARGIN_TOP - MARGIN_BOTTOM).max(1));
                    let next_y = (start_y + dy / avail_y).clamp(0.15, 0.88);
                    ux.0.cfg.borrow_mut().persistent.y_ratio = next_y;
                    ux.sync_layout();
                    ux.schedule_save();
                }
            }
        });

        let weak_end = Rc::downgrade(&self.0);
        drag.connect_drag_end(move |gesture, dx, dy| {
            let Some(inner) = weak_end.upgrade() else {
                return;
            };
            let ux = TabletUx(inner);
            ux.cancel_hold_timer();
            let tracked_seq = ux.0.active_sequence.borrow_mut().take();
            let genuine_release = gesture
                .last_event(tracked_seq.as_ref())
                .is_some_and(|ev| is_genuine_release_event(ev.event_type()));
            let (sx, sy) = ux.0.drag_start_px.get();
            let (end_x, end_y) = (sx + dx, sy + dy);
            let mode = ux.0.gesture_mode.replace(GestureMode::None);
            let moved_in_stroke = ux.0.stroke_moved.replace(false);

            if !genuine_release {
                // Recognition broken (e.g. second finger touch-begin): cancel cleanly, never commit
                ux.set_hovered_sector(None);
                if mode == GestureMode::RadialStroke {
                    ux.close_radial();
                } else {
                    ux.0.pill_hit.set_opacity(1.0);
                    ux.0.orb_btn.set_opacity(1.0);
                    ux.update_hub_label();
                }
                ux.flush_pending_reload();
                return;
            }

            match mode {
                GestureMode::None => {}
                GestureMode::RadialStroke => {
                    if !moved_in_stroke {
                        // Stationary long-press release (within slop) -> pin open in Tap Mode
                        ux.0.radial_tap_mode.set(true);
                        ux.set_hovered_sector(None);
                        ux.update_hub_label();
                        ux.sync_layout();
                    } else if let Some(geom) = ux.0.fan_geom.get() {
                        let count = ux.0.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
                        match hit_test_radial_sector(
                            geom,
                            count,
                            end_x,
                            end_y,
                            FAN_STROKE_OUTER_SLOP,
                        ) {
                            RadialHit::Sector(idx) => {
                                let action = ux
                                    .0
                                    .frozen_items
                                    .borrow()
                                    .get(idx)
                                    .map(|item| item.action.clone());
                                ux.close_radial();
                                if let (Some(action), Some(osk)) = (action, ux.0.osk.as_ref()) {
                                    osk.execute_action(&action);
                                }
                            }
                            RadialHit::Center => {
                                // Release inside center deadzone -> stay open in Tap Mode with footer
                                ux.0.radial_tap_mode.set(true);
                                ux.set_hovered_sector(None);
                                ux.update_hub_label();
                                ux.sync_layout();
                            }
                            RadialHit::Outside => {
                                ux.close_radial();
                            }
                        }
                    } else {
                        ux.close_radial();
                    }
                }
                GestureMode::RadialTap => {
                    if let Some(geom) = ux.0.fan_geom.get() {
                        let count = ux.0.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
                        match hit_test_radial_sector(
                            geom,
                            count,
                            end_x,
                            end_y,
                            FAN_TAP_OUTER_SLOP,
                        ) {
                            RadialHit::Sector(idx) => {
                                let action = ux
                                    .0
                                    .frozen_items
                                    .borrow()
                                    .get(idx)
                                    .map(|item| item.action.clone());
                                ux.close_radial();
                                if let (Some(action), Some(osk)) = (action, ux.0.osk.as_ref()) {
                                    osk.execute_action(&action);
                                }
                            }
                            RadialHit::Center => {
                                ux.set_hovered_sector(None);
                                ux.update_hub_label();
                            }
                            RadialHit::Outside => {
                                ux.close_radial();
                            }
                        }
                    } else {
                        ux.close_radial();
                    }
                }
                GestureMode::PillHandle | GestureMode::OrbHandle => {
                    let elapsed_ms = ux
                        .0
                        .drag_begin_at
                        .take()
                        .map(|t| t.elapsed().as_secs_f64() * 1000.0)
                        .unwrap_or(0.0);
                    if !ux.0.drag_moved.get() {
                        ux.open_radial_from_handle_tap();
                    } else if mode == GestureMode::OrbHandle {
                        let (raw_x, raw_y) = {
                            let cfg = ux.0.cfg.borrow();
                            (cfg.persistent.orb_x_ratio, cfg.persistent.y_ratio)
                        };
                        let (side, snap_x, snap_y) =
                            resolve_orb_release_snap(raw_x, raw_y, dx, dy, elapsed_ms);
                        {
                            let mut cfg = ux.0.cfg.borrow_mut();
                            cfg.persistent.side = side;
                            cfg.persistent.orb_x_ratio = snap_x;
                            cfg.persistent.y_ratio = snap_y;
                        }
                        ux.sync_layout();
                        ux.schedule_save();
                    } else {
                        let raw_y = ux.0.cfg.borrow().persistent.y_ratio;
                        let snap_y = resolve_pill_vertical_release(raw_y, dy, elapsed_ms);
                        if (snap_y - raw_y).abs() > 1e-4 {
                            ux.0.cfg.borrow_mut().persistent.y_ratio = snap_y;
                            ux.sync_layout();
                            ux.schedule_save();
                        }
                    }
                }
            }
            ux.flush_pending_reload();
        });

        let weak_cancel = Rc::downgrade(&self.0);
        drag.connect_cancel(move |_, _| {
            if let Some(inner) = weak_cancel.upgrade() {
                TabletUx(inner).cancel_active_gesture();
            }
        });

        self.0.canvas.add_controller(drag);

        // One-tap 6-zone perimeter jump buttons for FloatingOrb / EdgePill
        for (preset, btn) in &self.0.radial_ui.snap_btns {
            let preset = *preset;
            let weak = Rc::downgrade(&self.0);
            btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    TabletUx(inner).jump_handle_to(preset);
                }
            });
        }

        // Instant left <-> right side swap button
        let weak = Rc::downgrade(&self.0);
        self.0.radial_ui.side_swap_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                TabletUx(inner).swap_handle_side();
            }
        });

        // Radial morph toggle button (EdgePill <-> FloatingOrb)
        let weak = Rc::downgrade(&self.0);
        self.0.radial_ui.morph_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let ux = TabletUx(inner);
                {
                    let mut cfg = ux.0.cfg.borrow_mut();
                    let next_morph = match cfg.persistent.morph {
                        PersistentMorph::EdgePill => PersistentMorph::FloatingOrb,
                        PersistentMorph::FloatingOrb | PersistentMorph::Hidden => {
                            PersistentMorph::EdgePill
                        }
                    };
                    // Sync side <-> orb_x_ratio on morph switch so the handle appears right where expected
                    match next_morph {
                        PersistentMorph::FloatingOrb => {
                            cfg.persistent.orb_x_ratio = match cfg.persistent.side {
                                HandAnchor::Left => 0.04,
                                HandAnchor::Right => 0.96,
                            };
                        }
                        PersistentMorph::EdgePill | PersistentMorph::Hidden => {}
                    }
                    cfg.persistent.morph = next_morph;
                    cfg.save_persistent_section();
                }
                ux.close_radial();
                ux.write_status();
            }
        });

        let weak = Rc::downgrade(&self.0);
        self.0.radial_ui.close_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                TabletUx(inner).close_radial();
            }
        });
    }

    fn cancel_hold_timer(&self) {
        if let Some(id) = self.0.hold_timer.take() {
            id.remove();
        }
    }

    fn schedule_save(&self) {
        self.0.save_dirty.set(true);
        if let Some(id) = self.0.save_timer.take() {
            id.remove();
        }
        let weak = Rc::downgrade(&self.0);
        let timer = glib::timeout_add_local_once(Duration::from_millis(SAVE_DEBOUNCE_MS), move || {
            if let Some(inner) = weak.upgrade() {
                inner.save_timer.borrow_mut().take();
                if inner.save_dirty.replace(false) {
                    inner.cfg.borrow().save_persistent_section();
                }
            }
        });
        self.0.save_timer.replace(Some(timer));
    }

    fn set_hovered_sector(&self, hovered: Option<usize>) {
        if self.0.hovered_sector.replace(hovered) == hovered {
            return;
        }
        for (i, lbl) in self.0.radial_ui.sector_labels.iter().enumerate() {
            if hovered == Some(i) {
                lbl.add_css_class("active");
            } else {
                lbl.remove_css_class("active");
            }
        }
        self.update_hub_label();
        self.0.radial_ui.fan_area.queue_draw();
    }

    fn update_hub_label(&self) {
        let text = if let Some(idx) = self.0.hovered_sector.get() {
            let items = self.0.frozen_items.borrow();
            items
                .get(idx)
                .map(|it| {
                    it.hint
                        .as_deref()
                        .filter(|h| !h.is_empty())
                        .unwrap_or(&it.label)
                        .to_string()
                })
                .unwrap_or_else(|| "✦".to_string())
        } else if self.0.radial_tap_mode.get() {
            "✦".to_string()
        } else {
            "松手固定".to_string()
        };
        self.0.radial_ui.hub_label.set_label(&text);
    }

    fn cancel_active_gesture(&self) {
        self.cancel_hold_timer();
        self.0.active_sequence.replace(None);
        let prev = self.0.gesture_mode.replace(GestureMode::None);
        self.0.drag_moved.set(false);
        self.0.stroke_moved.set(false);
        self.set_hovered_sector(None);
        if prev == GestureMode::RadialStroke {
            self.close_radial();
        } else {
            self.0.pill_hit.set_opacity(1.0);
            self.0.orb_btn.set_opacity(1.0);
            self.update_hub_label();
        }
        self.flush_pending_reload();
    }

    fn flush_pending_reload(&self) {
        if self.0.gesture_mode.get() == GestureMode::None
            && self.0.pending_reload_sync.replace(false)
        {
            self.reload_from_disk();
        }
    }

    fn enter_one_stroke_radial(&self, anchor_y_px: i32, already_moved: bool) {
        if self.0.clipboard.action_locked() {
            return;
        }
        let (sw, _sh) = monitor_size(&self.0.window).unwrap_or((1472, 920));
        let side = if let Some(hr) = self.0.handle_rect.get() {
            if hr.x + hr.w / 2 < sw / 2 {
                HandAnchor::Left
            } else {
                HandAnchor::Right
            }
        } else {
            self.0.frozen_side.get()
        };
        self.0.gesture_mode.set(GestureMode::RadialStroke);
        self.0.stroke_moved.set(already_moved);
        let anchor_x = self.orb_anchor_x();
        self.0.radial_anchor.set((side, anchor_x, anchor_y_px));
        self.0.radial_tap_mode.set(false);
        self.0.radial_open.set(true);
        self.0.hovered_sector.set(None);
        // Visually hide handle via opacity only — never set_visible(false) during active stroke
        self.0.pill_hit.set_opacity(0.0);
        self.0.orb_btn.set_opacity(0.0);
        self.rebuild_radial_items();
        self.sync_layout();
    }

    fn open_radial_from_handle_tap(&self) {
        if self.0.clipboard.action_locked() {
            return;
        }
        let (sw, sh) = monitor_size(&self.0.window).unwrap_or((1472, 920));
        let (side, y_px) = if let Some(hr) = self.0.handle_rect.get() {
            let side = if hr.x + hr.w / 2 < sw / 2 {
                HandAnchor::Left
            } else {
                HandAnchor::Right
            };
            (side, hr.y + hr.h / 2)
        } else {
            let cfg = self.0.cfg.borrow();
            (
                cfg.persistent.side,
                (f64::from(sh) * cfg.persistent.y_ratio).round() as i32,
            )
        };
        self.open_radial_at_position(side, self.orb_anchor_x(), y_px);
    }

    fn orb_anchor_x(&self) -> Option<i32> {
        if self.0.cfg.borrow().persistent.morph == PersistentMorph::FloatingOrb {
            return self.0.handle_rect.get().map(|rect| rect.x + rect.w / 2);
        }
        None
    }

    fn open_radial_at(&self, side: HandAnchor, y_px: i32) {
        self.open_radial_at_position(side, None, y_px);
    }

    fn open_radial_at_position(&self, side: HandAnchor, x: Option<i32>, y_px: i32) {
        if self.0.clipboard.action_locked() {
            return;
        }
        let items = self.0.cfg.borrow().persistent.radial_items.clone();
        self.0.frozen_items.replace(items);
        self.0.radial_anchor.set((side, x, y_px));
        self.0.radial_tap_mode.set(true);
        self.0.radial_open.set(true);
        self.0.hovered_sector.set(None);
        self.rebuild_radial_items();
        self.sync_layout();
    }

    fn close_radial(&self) {
        self.0.radial_open.set(false);
        self.0.radial_tap_mode.set(false);
        self.0.hovered_sector.set(None);
        self.0.fan_geom.set(None);
        self.0.pill_hit.set_opacity(1.0);
        self.0.orb_btn.set_opacity(1.0);
        for lbl in &self.0.radial_ui.sector_labels {
            lbl.remove_css_class("active");
        }
        self.sync_layout();
    }

    fn jump_handle_to(&self, preset: HandleSnapPreset) {
        let (x, y) = preset.target();
        {
            let mut cfg = self.0.cfg.borrow_mut();
            if !preset.supports(cfg.persistent.morph) {
                return;
            }
            if x != 0.50 {
                cfg.persistent.side = if x < 0.50 { HandAnchor::Left } else { HandAnchor::Right };
            }
            cfg.persistent.orb_x_ratio = x;
            cfg.persistent.y_ratio = y;
            cfg.save_persistent_section();
        }
        self.close_radial();
        self.write_status();
    }

    fn swap_handle_side(&self) {
        {
            let mut cfg = self.0.cfg.borrow_mut();
            let next_side = cfg.persistent.side.toggled();
            cfg.persistent.side = next_side;
            cfg.persistent.orb_x_ratio = match next_side {
                HandAnchor::Left => 0.04,
                HandAnchor::Right => 0.96,
            };
            cfg.save_persistent_section();
        }
        self.close_radial();
        self.write_status();
    }

    fn rebuild_radial_items(&self) {
        let inner = &self.0;
        let morph = inner.cfg.borrow().persistent.morph;
        // Keep frozen_items untouched while any pointer/touch gesture sequence is active
        if inner.gesture_mode.get() == GestureMode::None {
            let fresh = inner.cfg.borrow().persistent.radial_items.clone();
            inner.frozen_items.replace(fresh);
        }
        let items = inner.frozen_items.borrow().clone();

        inner.radial_ui.morph_btn.set_label(match morph {
            PersistentMorph::EdgePill => "悬浮球",
            PersistentMorph::FloatingOrb | PersistentMorph::Hidden => "贴边胶囊",
        });

        for (i, lbl) in inner.radial_ui.sector_labels.iter().enumerate() {
            if let Some(item) = items.get(i) {
                lbl.set_label(&item.label);
                lbl.set_visible(true);
            } else {
                lbl.set_label("");
                lbl.set_visible(false);
            }
        }

        // Rebuild overflow items (7–8) in Tap Mode footer with bounded ellipsized labels
        let overflow = &inner.radial_ui.overflow_box;
        while let Some(child) = overflow.first_child() {
            overflow.remove(&child);
        }
        for item in items.iter().skip(FAN_MAX_SECTORS) {
            let lbl = gtk::Label::builder()
                .label(&item.label)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(8)
                .single_line_mode(true)
                .build();
            let btn = gtk::Button::builder()
                .child(&lbl)
                .css_classes(["tablet-ux-footer-btn"])
                .focusable(false)
                .build();
            let action = item.action.clone();
            let weak = Rc::downgrade(&self.0);
            btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let ux = TabletUx(inner);
                    ux.close_radial();
                    if let Some(osk) = ux.0.osk.as_ref() {
                        osk.execute_action(&action);
                    }
                }
            });
            overflow.append(&btn);
        }
        self.update_hub_label();
        inner.radial_ui.fan_area.queue_draw();
    }

    fn sync_layout(&self) {
        let inner = &self.0;
        if inner.clipboard.action_locked() {
            self.cancel_hold_timer();
            inner.gesture_mode.set(GestureMode::None);
            inner.radial_open.set(false);
            inner.radial_tap_mode.set(false);
            inner.hovered_sector.set(None);
            inner.fan_geom.set(None);
            inner.pill_hit.set_opacity(1.0);
            inner.orb_btn.set_opacity(1.0);
            inner.pill_hit.set_visible(false);
            inner.orb_btn.set_visible(false);
            inner.radial_ui.fan_host.set_visible(false);
            inner.radial_ui.footer.set_visible(false);
            inner.handle_rect.set(None);
            inner.radial_rect.set(None);
            inner.footer_rect.set(None);
            inner.window.set_visible(false);
            self.apply_input_region();
            return;
        }

        let (sw, sh) = monitor_size(&inner.window).unwrap_or((1472, 920));
        let (morph, side, y_ratio, orb_x_ratio) = {
            let cfg = inner.cfg.borrow();
            (
                cfg.persistent.morph,
                cfg.persistent.side,
                cfg.persistent.y_ratio,
                cfg.persistent.orb_x_ratio,
            )
        };
        let handle = compute_handle_rect((sw, sh), morph, side, y_ratio, orb_x_ratio);
        inner.handle_rect.set(handle);

        match (morph, handle) {
            (PersistentMorph::EdgePill, Some(r)) => {
                inner.canvas.move_(&inner.pill_hit, f64::from(r.x), f64::from(r.y));
                inner.pill_hit.set_visible(true);
                inner.orb_btn.set_visible(false);
            }
            (PersistentMorph::FloatingOrb, Some(r)) => {
                inner.canvas.move_(&inner.orb_btn, f64::from(r.x), f64::from(r.y));
                inner.orb_btn.set_visible(true);
                inner.pill_hit.set_visible(false);
            }
            _ => {
                inner.pill_hit.set_visible(false);
                inner.orb_btn.set_visible(false);
            }
        }

        if inner.radial_open.get() {
            let (anchor_side, anchor_x, anchor_y) = inner.radial_anchor.get();
            let geom = compute_radial_fan_geometry((sw, sh), anchor_side, anchor_x, anchor_y);
            inner.fan_geom.set(Some(geom));
            inner.radial_ui.fan_host.set_size_request(geom.w, geom.h);
            inner.radial_ui.fan_area.set_size_request(geom.w, geom.h);
            inner
                .canvas
                .move_(&inner.radial_ui.fan_host, f64::from(geom.origin_x), f64::from(geom.origin_y));

            // Position sector labels at polar midpoints inside `fan_host`
            let count = inner.frozen_items.borrow().len().min(FAN_MAX_SECTORS);
            let r_mid = (geom.inner_r + geom.outer_r) * 0.52;
            for (i, lbl) in inner.radial_ui.sector_labels.iter().enumerate() {
                if i < count {
                    let (a0, a1) = sector_angle_bounds(geom.side, i, count);
                    let a_mid = (a0 + a1) * 0.5;
                    let lx = geom.local_cx + r_mid * a_mid.cos() - 38.0;
                    let ly = geom.local_cy + r_mid * a_mid.sin() - 18.0;
                    inner.radial_ui.fan_host.move_(lbl, lx, ly);
                    lbl.set_visible(true);
                } else {
                    lbl.set_visible(false);
                }
            }
            inner
                .radial_ui
                .fan_host
                .move_(&inner.radial_ui.hub_label, geom.local_cx - 36.0, geom.local_cy - 16.0);
            inner.radial_ui.fan_host.set_visible(true);
            inner.radial_ui.fan_area.queue_draw();
            inner.radial_rect.set(Some(Rect {
                x: geom.origin_x,
                y: geom.origin_y,
                w: geom.w,
                h: geom.h,
            }));

            if inner.radial_tap_mode.get() {
                for (preset, btn) in &inner.radial_ui.snap_btns {
                    btn.set_visible(preset.supports(morph));
                    if preset.matches(morph, side, orb_x_ratio, y_ratio) {
                        btn.add_css_class("active");
                    } else {
                        btn.remove_css_class("active");
                    }
                }
                let max_fw = (sw - 2 * MARGIN_X).max(160);
                // Clear stale clamped size request and show before measuring so GTK4
                // computes real natural dimensions instead of returning (0, 0) while hidden.
                inner.radial_ui.footer.set_size_request(-1, -1);
                inner.radial_ui.footer.set_visible(true);
                let (min_req, nat_req) = inner.radial_ui.footer.preferred_size();
                let fw = nat_req
                    .width()
                    .max(min_req.width())
                    .max(geom.w)
                    .min(max_fw);
                let fh = nat_req.height().max(FAN_FOOTER_H);
                let fx = geom.origin_x.clamp(MARGIN_X, (sw - fw - MARGIN_X).max(MARGIN_X));
                let fy = (geom.origin_y + geom.h + FAN_FOOTER_GAP)
                    .min((sh - fh - MARGIN_BOTTOM).max(MARGIN_TOP));
                inner.radial_ui.footer.set_size_request(fw, fh);
                inner.canvas.move_(&inner.radial_ui.footer, f64::from(fx), f64::from(fy));
                inner.footer_rect.set(Some(Rect {
                    x: fx,
                    y: fy,
                    w: fw,
                    h: fh,
                }));
            } else {
                inner.radial_ui.footer.set_visible(false);
                inner.footer_rect.set(None);
            }
        } else {
            inner.radial_ui.fan_host.set_visible(false);
            inner.radial_ui.footer.set_visible(false);
            inner.radial_rect.set(None);
            inner.footer_rect.set(None);
        }

        let need_window = handle.is_some() || inner.radial_open.get();
        if need_window {
            if !inner.window.is_visible() {
                inner.window.present();
            }
        } else if inner.window.is_visible() {
            inner.window.set_visible(false);
        }
        self.apply_input_region();
    }

    fn apply_input_region(&self) {
        let inner = &self.0;
        let Some(surface) = inner.window.surface() else {
            return;
        };
        let region = gtk::cairo::Region::create();
        if !inner.clipboard.action_locked() {
            let (dx, dy) = inner.window.surface_transform();
            let ox = dx.floor() as i32;
            let oy = dy.floor() as i32;
            if inner.radial_open.get() && inner.radial_tap_mode.get() {
                // Full screen accepts taps only in Tap Mode so outside taps dismiss it
                let (sw, sh) = monitor_size(&inner.window).unwrap_or((1472, 920));
                let _ = region.union_rectangle(&gtk::cairo::RectangleInt::new(ox, oy, sw, sh));
            } else if let Some(hr) = inner.handle_rect.get() {
                let _ = region.union_rectangle(&gtk::cairo::RectangleInt::new(
                    ox + hr.x,
                    oy + hr.y,
                    hr.w,
                    hr.h,
                ));
            }
        }
        surface.set_input_region(Some(&region));
    }

    /// Zero-polling `gio::FileMonitor` (`inotify`) watching `~/.config/buntos` for atomic
    /// rewrites of `tablet-ux.toml` and `tablet-ux.css`.
    fn setup_file_monitor(&self) {
        let Some(dir) = config_dir() else {
            return;
        };
        if let Err(err) = fs::create_dir_all(&dir) {
            eprintln!("bunt-shell: could not create {}: {err}", dir.display());
            return;
        }
        let gfile = gio::File::for_path(&dir);
        let monitor = match gfile.monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) {
            Ok(m) => m,
            Err(err) => {
                eprintln!(
                    "bunt-shell: failed to watch {} via gio::FileMonitor: {err}",
                    dir.display()
                );
                return;
            }
        };
        let weak = Rc::downgrade(&self.0);
        monitor.connect_changed(move |_, file, other_file, _| {
            let is_target = |f: &gio::File| {
                f.basename()
                    .and_then(|b| b.to_str().map(str::to_owned))
                    .is_some_and(|n| n == "tablet-ux.toml" || n == "tablet-ux.css")
            };
            let hit = is_target(file) || other_file.is_some_and(is_target);
            if !hit {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                TabletUx(inner).schedule_reload();
            }
        });
        self.0.monitor.replace(Some(monitor));
    }

    fn schedule_reload(&self) {
        if let Some(id) = self.0.reload_timer.take() {
            id.remove();
        }
        let weak = Rc::downgrade(&self.0);
        let timer = glib::timeout_add_local_once(Duration::from_millis(RELOAD_DEBOUNCE_MS), move || {
            if let Some(inner) = weak.upgrade() {
                inner.reload_timer.borrow_mut().take();
                TabletUx(inner).reload_from_disk();
            }
        });
        self.0.reload_timer.replace(Some(timer));
    }

    fn reload_from_disk(&self) {
        // Defer full config/CSS application while any touch/drag gesture is active so
        // unsaved orb/pill coordinates, pending saves, and frozen radial items stay intact.
        if self.0.gesture_mode.get() != GestureMode::None {
            self.0.pending_reload_sync.set(true);
            return;
        }

        // 1. Validate & hot-reload tablet-ux.toml (keep last-good on error)
        if let Some(path) = tablet_ux_config_path() {
            match fs::read_to_string(&path) {
                Ok(content) => match TabletUxConfig::parse_str(&content) {
                    Ok(disk_cfg) => {
                        let preserve_persistent = self.0.save_dirty.get();
                        let preserve_keyboard = self
                            .0
                            .osk
                            .as_ref()
                            .is_some_and(|osk| osk.has_pending_save());
                        let merged_cfg = {
                            let live = self.0.cfg.borrow();
                            reconcile_disk_reload(
                                &live,
                                disk_cfg,
                                preserve_persistent,
                                preserve_keyboard,
                            )
                        };
                        let changed = *self.0.cfg.borrow() != merged_cfg;
                        self.0.cfg.replace(merged_cfg.clone());
                        self.0.last_toml_error.replace(None);
                        if changed {
                            if let Some(osk) = self.0.osk.as_ref() {
                                osk.reload_tablet_config(merged_cfg);
                            }
                            self.rebuild_radial_items();
                            self.sync_layout();
                        }
                    }
                    Err(err) => {
                        eprintln!("bunt-shell: invalid tablet-ux.toml (keeping last-good): {err}");
                        self.0.last_toml_error.replace(Some(err));
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.0.last_toml_error.replace(None);
                }
                Err(err) => {
                    self.0
                        .last_toml_error
                        .replace(Some(format!("读取配置失败: {err}")));
                }
            }
        }

        // 2. Validate & hot-reload tablet-ux.css (keep last-good on parse error)
        self.apply_css_if_present();

        // 3. Atomically publish reload status JSON for tablet AI agent / tb-ux-ctl
        self.write_status();
    }

    fn apply_css_if_present(&self) {
        let Some(css_path) = tablet_ux_css_path() else {
            return;
        };
        let Some(display) = gdk::Display::default() else {
            return;
        };
        match fs::read_to_string(&css_path) {
            Ok(css) => {
                let candidate = gtk::CssProvider::new();
                let parse_err: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
                let parse_err_cb = parse_err.clone();
                candidate.connect_parsing_error(move |_, section, error| {
                    let mut slot = parse_err_cb.borrow_mut();
                    if slot.is_none() {
                        let loc = section.start_location();
                        *slot = Some(format!(
                            "line {}: {}",
                            loc.lines() + 1,
                            error.message()
                        ));
                    }
                });
                candidate.load_from_string(&css);
                if let Some(err) = parse_err.borrow().clone() {
                    eprintln!("bunt-shell: invalid tablet-ux.css (keeping last-good): {err}");
                    self.0.last_css_error.replace(Some(err));
                    return;
                }
                if let Some(old) = self.0.css_provider.replace(Some(candidate.clone())) {
                    gtk::style_context_remove_provider_for_display(&display, &old);
                }
                gtk::style_context_add_provider_for_display(
                    &display,
                    &candidate,
                    gtk::STYLE_PROVIDER_PRIORITY_USER,
                );
                self.0.last_css_error.replace(None);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(old) = self.0.css_provider.take() {
                    gtk::style_context_remove_provider_for_display(&display, &old);
                }
                self.0.last_css_error.replace(None);
            }
            Err(err) => {
                self.0
                    .last_css_error
                    .replace(Some(format!("读取 CSS 失败: {err}")));
            }
        }
    }

    fn write_status(&self) {
        let Some(path) = tablet_ux_status_path() else {
            return;
        };
        let cfg = self.0.cfg.borrow();
        let toml_error = self.0.last_toml_error.borrow().clone();
        let css_error = self.0.last_css_error.borrow().clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let status = ReloadStatus {
            ok: toml_error.is_none() && css_error.is_none(),
            updated_epoch_sec: now,
            toml_error,
            css_error,
            active_prototype: prototype_name(cfg.keyboard.prototype).to_string(),
            active_morph: morph_name(cfg.persistent.morph).to_string(),
            profiles_count: cfg.profiles.len(),
            radial_count: cfg.persistent.radial_items.len(),
        };
        if let Err(err) = write_status_atomic(&path, &status) {
            eprintln!(
                "bunt-shell: failed to write tablet-ux status {}: {err}",
                path.display()
            );
        }
    }
}

fn build_radial_ui() -> RadialUi {
    let fan_host = gtk::Fixed::new();
    fan_host.set_size_request(FAN_W, FAN_H);
    fan_host.set_can_target(false);
    fan_host.set_visible(false);

    let fan_area = gtk::DrawingArea::new();
    fan_area.set_size_request(FAN_W, FAN_H);
    fan_area.set_can_target(false);
    fan_host.put(&fan_area, 0.0, 0.0);

    let sector_labels: [gtk::Label; FAN_MAX_SECTORS] = std::array::from_fn(|_| {
        let lbl = gtk::Label::builder()
            .label("")
            .css_classes(["tablet-ux-fan-label"])
            .width_request(76)
            .height_request(36)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .justify(gtk::Justification::Center)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .lines(2)
            .wrap(true)
            .can_target(false)
            .build();
        fan_host.put(&lbl, 0.0, 0.0);
        lbl
    });

    let hub_label = gtk::Label::builder()
        .label("✦")
        .css_classes(["tablet-ux-hub-label"])
        .width_request(72)
        .height_request(32)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .justify(gtk::Justification::Center)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .can_target(false)
        .build();
    fan_host.put(&hub_label, 0.0, 0.0);

    let footer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["tablet-ux-radial-footer"])
        .visible(false)
        .build();
    let snap_grid = gtk::Grid::builder()
        .column_spacing(4)
        .row_spacing(4)
        .column_homogeneous(true)
        .build();
    let snap_btns = HandleSnapPreset::GRID.map(|(preset, column, row)| {
        let btn = gtk::Button::builder()
            .label(preset.label())
            .css_classes(["tablet-ux-footer-btn"])
            .focusable(false)
            .tooltip_text("移动悬浮球或贴边把手")
            .build();
        snap_grid.attach(&btn, column, row, 1, 1);
        (preset, btn)
    });
    let ctrl_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let overflow_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .hexpand(true)
        .build();
    let side_swap_btn = gtk::Button::builder()
        .label("⇄换侧")
        .css_classes(["tablet-ux-footer-btn"])
        .focusable(false)
        .tooltip_text("在左右侧之间一键对调")
        .build();
    let morph_btn = gtk::Button::builder()
        .label("悬浮球")
        .css_classes(["tablet-ux-footer-btn"])
        .focusable(false)
        .build();
    let close_btn = gtk::Button::builder()
        .label("✕")
        .css_classes(["tablet-ux-footer-btn"])
        .focusable(false)
        .build();
    ctrl_row.append(&overflow_box);
    ctrl_row.append(&side_swap_btn);
    ctrl_row.append(&morph_btn);
    ctrl_row.append(&close_btn);
    footer.append(&snap_grid);
    footer.append(&ctrl_row);

    RadialUi {
        fan_host,
        fan_area,
        sector_labels,
        hub_label,
        footer,
        snap_btns,
        side_swap_btn,
        overflow_box,
        morph_btn,
        close_btn,
    }
}

fn monitor_size(window: &gtk::ApplicationWindow) -> Option<(i32, i32)> {
    let display = WidgetExt::display(window);
    window
        .surface()
        .and_then(|surface| display.monitor_at_surface(&surface))
        .or_else(|| display.monitors().item(0).and_downcast::<gdk::Monitor>())
        .map(|monitor| {
            let geom = monitor.geometry();
            (geom.width(), geom.height())
        })
}

/// Only genuine initial press events may start a radial/handle gesture.
/// Rejects GTK4 `TouchUpdate`/`MotionNotify` re-recognition of a surviving finger
/// after a second-finger touch broke an earlier gesture.
pub(crate) fn is_fresh_press_event(event_type: gdk::EventType) -> bool {
    matches!(
        event_type,
        gdk::EventType::TouchBegin | gdk::EventType::ButtonPress
    )
}

/// Only genuine release events for the tracked sequence may commit a gesture.
pub(crate) fn is_genuine_release_event(event_type: gdk::EventType) -> bool {
    matches!(
        event_type,
        gdk::EventType::TouchEnd | gdk::EventType::ButtonRelease
    )
}

/// Reconcile an incoming disk `TabletUxConfig` against unsaved live local edits.
/// Keeps live `persistent` coordinates while an orb/pill save is pending, and keeps
/// live `keyboard` settings while a Tuner slider save is pending, so a 150ms file-monitor
/// event (including self-generated writes) never clobbers unsaved user adjustments.
pub(crate) fn reconcile_disk_reload(
    live: &TabletUxConfig,
    disk: TabletUxConfig,
    preserve_local_persistent: bool,
    preserve_local_keyboard: bool,
) -> TabletUxConfig {
    let mut merged = disk.sanitized();
    if preserve_local_persistent {
        merged.persistent = live.persistent.clone();
    }
    if preserve_local_keyboard {
        merged.keyboard = live.keyboard.clone();
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn handle_and_radial_geometry_stay_within_screen_bounds() {
        let screen = (1472, 920);
        let pill_r = compute_handle_rect(screen, PersistentMorph::EdgePill, HandAnchor::Right, 0.66, 0.94)
            .unwrap();
        assert_eq!(pill_r.x + pill_r.w, 1472);
        assert!(pill_r.y >= MARGIN_TOP && pill_r.y + pill_r.h <= screen.1 - MARGIN_BOTTOM);

        let pill_l = compute_handle_rect(screen, PersistentMorph::EdgePill, HandAnchor::Left, 0.2, 0.1)
            .unwrap();
        assert_eq!(pill_l.x, 0);

        let orb = compute_handle_rect(screen, PersistentMorph::FloatingOrb, HandAnchor::Right, 0.5, 0.9)
            .unwrap();
        assert_eq!(orb.w, ORB_SIZE);
        assert_eq!(orb.h, ORB_SIZE);
        assert!(orb.x >= MARGIN_X && orb.x + orb.w <= screen.0 - MARGIN_X);

        assert_eq!(
            compute_handle_rect(screen, PersistentMorph::Hidden, HandAnchor::Right, 0.5, 0.5),
            None
        );

        let rad_r = compute_radial_rect(screen, HandAnchor::Right, 900);
        assert!(rad_r.x >= MARGIN_X && rad_r.x + rad_r.w <= screen.0 - MARGIN_X);
        assert!(rad_r.y >= MARGIN_TOP && rad_r.y + rad_r.h <= screen.1 - MARGIN_BOTTOM);
    }

    #[test]
    fn radial_sector_hit_testing_covers_all_6_sectors_left_and_right_hands() {
        let screen = (1963, 1227);
        for side in [HandAnchor::Left, HandAnchor::Right] {
            let geom = compute_radial_fan_geometry(screen, side, None, 720);
            // Center deadzone
            assert_eq!(
                hit_test_radial_sector(geom, 6, geom.center_x, geom.center_y, 0.0),
                RadialHit::Center
            );
            assert_eq!(
                hit_test_radial_sector(geom, 6, geom.center_x + 20.0, geom.center_y - 10.0, 0.0),
                RadialHit::Center
            );
            // Each of the 6 sectors hits its exact index at polar midpoint
            let r_mid = (FAN_INNER_R + FAN_OUTER_R) * 0.5;
            for idx in 0..6 {
                let (a0, a1) = sector_angle_bounds(side, idx, 6);
                let mid = (a0 + a1) * 0.5;
                let px = geom.center_x + r_mid * mid.cos();
                let py = geom.center_y + r_mid * mid.sin();
                assert_eq!(
                    hit_test_radial_sector(geom, 6, px, py, 0.0),
                    RadialHit::Sector(idx),
                    "side={side:?} idx={idx}"
                );
            }
            // Behind the bezel (opposite direction) must be Outside
            let behind_x = match side {
                HandAnchor::Left => geom.center_x - 90.0,
                HandAnchor::Right => geom.center_x + 90.0,
            };
            assert_eq!(
                hit_test_radial_sector(geom, 6, behind_x, geom.center_y, 28.0),
                RadialHit::Outside
            );
            // Far outside outer ring + slop must be Outside
            let far_x = match side {
                HandAnchor::Left => geom.center_x + FAN_OUTER_R + 40.0,
                HandAnchor::Right => geom.center_x - FAN_OUTER_R - 40.0,
            };
            assert_eq!(
                hit_test_radial_sector(geom, 6, far_x, geom.center_y, 28.0),
                RadialHit::Outside
            );
        }
    }

    #[test]
    fn radial_fan_center_stays_within_screen_bounds_at_all_corners() {
        for screen in [(1963, 1227), (1472, 920), (800, 600), (640, 320)] {
            for side in [HandAnchor::Left, HandAnchor::Right] {
                for y in [0, 40, screen.1 / 2, screen.1 - 10, screen.1 + 100] {
                    let g = compute_radial_fan_geometry(screen, side, None, y);
                    assert!(g.origin_x >= MARGIN_X);
                    assert!(g.origin_x + g.w <= screen.0 - MARGIN_X);
                    assert!(g.origin_y >= MARGIN_TOP);
                    assert!(
                        g.origin_y + g.h + FAN_FOOTER_H + FAN_FOOTER_GAP
                            <= screen.1 - MARGIN_BOTTOM
                    );
                    // Highlighted outer arc must fit cleanly inside the drawing area height
                    assert!(g.local_cy - (g.outer_r + 3.0) >= 0.0);
                    assert!(g.local_cy + (g.outer_r + 3.0) <= f64::from(g.h));
                }
            }
        }
    }

    #[test]
    fn script_validator_enforces_basename_no_symlink_and_safe_permissions() {
        let dir = std::env::temp_dir().join(format!("buntos-actions-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let uid = current_euid();

        // Reject path traversal, hidden names, and leading hyphen
        assert!(validate_action_script(&dir, "../evil.sh", uid).is_err());
        assert!(validate_action_script(&dir, "sub/run.sh", uid).is_err());
        assert!(validate_action_script(&dir, ".hidden.sh", uid).is_err());
        assert!(validate_action_script(&dir, "-flag.sh", uid).is_err());
        assert!(validate_action_script(&dir, "", uid).is_err());

        // Valid 0700 script passes
        let good = dir.join("open-notes.sh");
        fs::write(&good, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&good, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(validate_action_script(&dir, "open-notes.sh", uid).unwrap(), good);

        // Wrong UID rejected
        assert!(validate_action_script(&dir, "open-notes.sh", uid.wrapping_add(1)).is_err());

        // Group/world-writable rejected
        fs::set_permissions(&good, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_action_script(&dir, "open-notes.sh", uid).is_err());

        // Non-executable rejected
        fs::set_permissions(&good, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(validate_action_script(&dir, "open-notes.sh", uid).is_err());

        // Symlink rejected
        let link = dir.join("link.sh");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert!(validate_action_script(&dir, "link.sh", uid).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_json_escapes_errors_and_writes_atomically() {
        let dir = std::env::temp_dir().join(format!("buntos-status-test-{}", std::process::id()));
        let path = dir.join("tablet-ux-status.json");
        let _ = fs::remove_dir_all(&dir);

        let status = ReloadStatus {
            ok: false,
            updated_epoch_sec: 1700000000,
            toml_error: Some("bad \"quote\"\nline 2".to_string()),
            css_error: None,
            active_prototype: "proto_b".to_string(),
            active_morph: "edge_pill".to_string(),
            profiles_count: 5,
            radial_count: 6,
        };
        write_status_atomic(&path, &status).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"ok\": false"));
        assert!(text.contains("bad \\\"quote\\\"\\nline 2"));
        assert!(text.contains("\"css_error\": null"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_finger_cancel_rejects_surviving_finger_touch_update_rerecognition() {
        // Step 1: Finger A begins on a sector -> accepted as fresh press
        assert!(is_fresh_press_event(gdk::EventType::TouchBegin));
        assert!(is_fresh_press_event(gdk::EventType::ButtonPress));

        // Step 2: Finger B touches canvas -> GTK breaks recognition while Finger A's
        // last event is TouchBegin/TouchUpdate (not TouchEnd) -> must NOT commit
        assert!(!is_genuine_release_event(gdk::EventType::TouchBegin));
        assert!(!is_genuine_release_event(gdk::EventType::TouchUpdate));
        assert!(!is_genuine_release_event(gdk::EventType::TouchCancel));

        // Step 3-4: Finger B lifts; Finger A moves slightly (TouchUpdate) and GTK
        // attempts to re-emit drag_begin on TouchUpdate -> MUST be rejected so the
        // subsequent TouchEnd cannot re-arm or fire a shortcut.
        assert!(!is_fresh_press_event(gdk::EventType::TouchUpdate));
        assert!(!is_fresh_press_event(gdk::EventType::MotionNotify));
        assert!(!is_fresh_press_event(gdk::EventType::TouchEnd));

        // Genuine release on a freshly started gesture commits cleanly
        assert!(is_genuine_release_event(gdk::EventType::TouchEnd));
        assert!(is_genuine_release_event(gdk::EventType::ButtonRelease));
    }

    #[test]
    fn reconcile_disk_reload_preserves_unsaved_orb_and_tuner_edits() {
        let mut live = TabletUxConfig::default();
        live.persistent.orb_x_ratio = 0.25;
        live.persistent.y_ratio = 0.42;
        live.keyboard.width_mm = 78.0;
        live.keyboard.row_height_px = 38;

        let mut disk = TabletUxConfig::default();
        disk.persistent.orb_x_ratio = 0.92;
        disk.persistent.y_ratio = 0.83;
        disk.keyboard.width_mm = 64.0;
        disk.keyboard.row_height_px = 42;
        if let Some(default_prof) = disk.profiles.get("default").cloned() {
            disk.profiles.insert("custom_app".to_string(), default_prof);
        }

        // 1. Mid-save orb drag: 150ms monitor event must preserve live orb coords while
        // still adopting external non-persistent edits (e.g. profiles).
        let after_orb = reconcile_disk_reload(&live, disk.clone(), true, false);
        assert!((after_orb.persistent.orb_x_ratio - 0.25).abs() < 1e-6);
        assert!((after_orb.persistent.y_ratio - 0.42).abs() < 1e-6);
        assert!((after_orb.keyboard.width_mm - 64.0).abs() < 1e-6);
        assert!(after_orb.profiles.contains_key("custom_app"));

        // 2. Post-reset immediate Tuner adjustment: self-generated monitor event from
        // the reset write must preserve live keyboard edits.
        let after_tuner = reconcile_disk_reload(&live, disk.clone(), false, true);
        assert!((after_tuner.keyboard.width_mm - 78.0).abs() < 1e-6);
        assert_eq!(after_tuner.keyboard.row_height_px, 38);
        assert!((after_tuner.persistent.orb_x_ratio - 0.92).abs() < 1e-6);

        // 3. No pending local edits: disk config applies in full.
        let clean = reconcile_disk_reload(&live, disk, false, false);
        assert!((clean.persistent.orb_x_ratio - 0.92).abs() < 1e-6);
        assert!((clean.keyboard.width_mm - 64.0).abs() < 1e-6);
    }

    #[test]
    fn centered_orb_radial_hits_the_drawn_hub_and_sectors() {
        for side in [HandAnchor::Left, HandAnchor::Right] {
            let geom = compute_radial_fan_geometry((1280, 800), side, Some(640), 405);
            let x = f64::from(geom.origin_x) + geom.local_cx;
            let y = f64::from(geom.origin_y) + geom.local_cy;
            assert!((x - 640.0).abs() <= 0.5);
            assert_eq!(hit_test_radial_sector(geom, 6, x, y, 0.0), RadialHit::Center);
            let radius = (geom.inner_r + geom.outer_r) / 2.0;
            for idx in 0..6 {
                let (start, end) = sector_angle_bounds(side, idx, 6);
                let angle = (start + end) / 2.0;
                let (dx, dy) = (radius * angle.cos(), radius * angle.sin());
                assert_eq!(
                    hit_test_radial_sector(geom, 6, x + dx, y + dy, 0.0),
                    RadialHit::Sector(idx)
                );
            }
        }
    }

    #[test]
    fn handle_presets_offer_centers_for_the_orb_and_six_pill_positions() {
        use HandleSnapPreset::{CenterTop, LeftTop};
        assert_eq!(CenterTop.target(), (0.50, 0.16));
        assert!(!CenterTop.supports(PersistentMorph::EdgePill));
        assert!(LeftTop.matches(PersistentMorph::EdgePill, HandAnchor::Left, 0.50, 0.16));
        assert!(!LeftTop.matches(PersistentMorph::FloatingOrb, HandAnchor::Left, 0.50, 0.16));
        assert!(CenterTop.matches(PersistentMorph::FloatingOrb, HandAnchor::Left, 0.50, 0.16));
    }

    #[test]
    fn orb_and_pill_fling_and_magnetic_edge_snap_work_across_directions() {
        // A short magnetic margin keeps the free-floating orb where it was dropped elsewhere.
        let (_, free_x, _) = resolve_orb_release_snap(0.32, 0.48, -120.0, 10.0, 400.0);
        assert!((free_x - 0.32).abs() < 1e-6);
        let (side, sx, sy) = resolve_orb_release_snap(0.09, 0.48, -120.0, 10.0, 400.0);
        assert_eq!(side, HandAnchor::Left);
        assert!((sx - 0.04).abs() < 1e-6);
        assert!((sy - 0.48).abs() < 1e-6);

        // 2. Fast short leftward flick from right side (0.90) projects straight to Left bezel!
        let (side_l, sx_l, sy_l) = resolve_orb_release_snap(0.86, 0.62, -72.0, -5.0, 55.0);
        assert_eq!(side_l, HandAnchor::Left);
        assert!((sx_l - 0.04).abs() < 1e-6);
        assert!((sy_l - 0.62).abs() < 1e-6);

        // 3. Fast diagonal up-right flick from bottom-left projects straight to RightTop (0.96, 0.16)
        let (side_rt, sx_rt, sy_rt) = resolve_orb_release_snap(0.12, 0.80, 68.0, -64.0, 60.0);
        assert_eq!(side_rt, HandAnchor::Right);
        assert!((sx_rt - 0.96).abs() < 1e-6);
        assert!((sy_rt - 0.16).abs() < 1e-6);

        // 4. EdgePill fast upward flick jumps to top zone (0.16), slow drag preserves exact Y
        assert!((resolve_pill_vertical_release(0.75, -80.0, 60.0) - 0.16).abs() < 1e-6);
        assert!((resolve_pill_vertical_release(0.75, 80.0, 60.0) - 0.86).abs() < 1e-6);
        assert!((resolve_pill_vertical_release(0.54, -80.0, 350.0) - 0.54).abs() < 1e-6);
    }
}

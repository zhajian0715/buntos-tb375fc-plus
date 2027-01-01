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
/// Radial workflow fan panel dimensions.
const RADIAL_W: i32 = 248;
const RADIAL_H: i32 = 228;
const MARGIN_X: i32 = 10;
const MARGIN_TOP: i32 = 40;
const MARGIN_BOTTOM: i32 = 16;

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

/// Compute the radial workflow fan rect anchored near `(anchor_side, anchor_y_px)`.
pub(crate) fn compute_radial_rect(
    screen: (i32, i32),
    anchor_side: HandAnchor,
    anchor_y_px: i32,
) -> Rect {
    let (sw, sh) = (screen.0.max(320), screen.1.max(320));
    let w = RADIAL_W.min((sw - 2 * MARGIN_X).max(200));
    let h = RADIAL_H.min((sh - MARGIN_TOP - MARGIN_BOTTOM).max(160));
    let raw_x = match anchor_side {
        HandAnchor::Left => PILL_HIT_W + 12,
        HandAnchor::Right => sw - PILL_HIT_W - 12 - w,
    };
    let raw_y = anchor_y_px - h / 2;
    let max_x = (sw - w - MARGIN_X).max(MARGIN_X);
    let max_y = (sh - h - MARGIN_BOTTOM).max(MARGIN_TOP);
    Rect {
        x: raw_x.clamp(MARGIN_X, max_x),
        y: raw_y.clamp(MARGIN_TOP, max_y),
        w,
        h,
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

struct RadialUi {
    container: gtk::Box,
    morph_btn: gtk::Button,
    close_btn: gtk::Button,
    flow: gtk::FlowBox,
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
    radial_anchor: Cell<(HandAnchor, i32)>,
    handle_rect: Cell<Option<Rect>>,
    radial_rect: Cell<Option<Rect>>,
    drag_origin: Cell<(f64, f64)>,
    drag_moved: Cell<bool>,
    hold_opened: Cell<bool>,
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

        // Edge Pill hit target wrapping a sleek 6×72 px visual pill
        let pill_hit = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(PILL_HIT_W)
            .height_request(PILL_HIT_H)
            .css_classes(["tablet-ux-pill-hit"])
            .build();
        let pill_bar = gtk::Box::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(6)
            .height_request(72)
            .css_classes(["tablet-ux-pill"])
            .build();
        pill_hit.append(&pill_bar);
        canvas.put(&pill_hit, 0.0, 0.0);

        // Draggable Floating Orb (44×44 px)
        let orb_btn = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(ORB_SIZE)
            .height_request(ORB_SIZE)
            .css_classes(["tablet-ux-orb"])
            .visible(false)
            .build();
        let orb_label = gtk::Label::builder()
            .label("✦")
            .hexpand(true)
            .vexpand(true)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        orb_btn.append(&orb_label);
        canvas.put(&orb_btn, 0.0, 0.0);

        let radial_ui = build_radial_ui();
        canvas.put(&radial_ui.container, 0.0, 0.0);

        let window = crate::layer_window(app, NAMESPACE);
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
            window.set_margin(edge, 0);
        }
        window.set_child(Some(&canvas));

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
            radial_anchor: Cell::new((HandAnchor::Right, 560)),
            handle_rect: Cell::new(None),
            radial_rect: Cell::new(None),
            drag_origin: Cell::new((0.0, 0.0)),
            drag_moved: Cell::new(false),
            hold_opened: Cell::new(false),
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
                TabletUx(inner).sync_layout();
            }
        });
        let weak_w = Rc::downgrade(&self.0);
        let id_w = monitor.connect_width_mm_notify(move |_| {
            if let Some(inner) = weak_w.upgrade() {
                TabletUx(inner).sync_layout();
            }
        });
        let weak_h = Rc::downgrade(&self.0);
        let id_h = monitor.connect_height_mm_notify(move |_| {
            if let Some(inner) = weak_h.upgrade() {
                TabletUx(inner).sync_layout();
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
                    TabletUx(inner).sync_layout();
                }
            });
            let weak_enter = weak.clone();
            surface.connect_enter_monitor(move |_, monitor| {
                if let Some(inner) = weak_enter.upgrade() {
                    let ux = TabletUx(inner);
                    ux.track_monitor_geometry(monitor);
                    ux.sync_layout();
                }
            });
            let weak_leave = weak.clone();
            surface.connect_leave_monitor(move |_, _| {
                if let Some(inner) = weak_leave.upgrade() {
                    let ux = TabletUx(inner);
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

    fn wire_gestures(&self) {
        // Click outside radial fan dismisses it
        let bg_click = gtk::GestureClick::new();
        let weak = Rc::downgrade(&self.0);
        bg_click.connect_pressed(move |_, _, x, y| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if !inner.radial_open.get() {
                return;
            }
            if let Some(rr) = inner.radial_rect.get() {
                let inside = x >= f64::from(rr.x)
                    && x <= f64::from(rr.x + rr.w)
                    && y >= f64::from(rr.y)
                    && y <= f64::from(rr.y + rr.h);
                if !inside {
                    TabletUx(inner).close_radial();
                }
            }
        });
        self.0.canvas.add_controller(bg_click);

        // EdgePill drag + hold gesture
        self.attach_handle_gesture(&self.0.pill_hit, false);
        // FloatingOrb drag + hold gesture
        self.attach_handle_gesture(&self.0.orb_btn, true);

        // Radial morph toggle button (EdgePill <-> FloatingOrb)
        let weak = Rc::downgrade(&self.0);
        self.0.radial_ui.morph_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let ux = TabletUx(inner);
                {
                    let mut cfg = ux.0.cfg.borrow_mut();
                    cfg.persistent.morph = match cfg.persistent.morph {
                        PersistentMorph::EdgePill => PersistentMorph::FloatingOrb,
                        PersistentMorph::FloatingOrb | PersistentMorph::Hidden => {
                            PersistentMorph::EdgePill
                        }
                    };
                    cfg.save_persistent_section();
                }
                ux.sync_layout();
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

    fn attach_handle_gesture(&self, widget: &gtk::Box, is_orb: bool) {
        let drag = gtk::GestureDrag::new();

        let weak_begin = Rc::downgrade(&self.0);
        drag.connect_drag_begin(move |_, _, _| {
            let Some(inner) = weak_begin.upgrade() else {
                return;
            };
            let ux = TabletUx(inner);
            if ux.0.clipboard.action_locked() {
                return;
            }
            ux.0.drag_moved.set(false);
            ux.0.hold_opened.set(false);
            let (ox, oy) = {
                let cfg = ux.0.cfg.borrow();
                (cfg.persistent.orb_x_ratio, cfg.persistent.y_ratio)
            };
            ux.0.drag_origin.set((ox, oy));

            let hold_ms = u64::from(ux.0.cfg.borrow().persistent.hold_ms);
            ux.cancel_hold_timer();
            let weak_hold = Rc::downgrade(&ux.0);
            let timer = glib::timeout_add_local_once(Duration::from_millis(hold_ms), move || {
                if let Some(inner) = weak_hold.upgrade() {
                    inner.hold_timer.borrow_mut().take();
                    if !inner.drag_moved.get() && !inner.clipboard.action_locked() {
                        inner.hold_opened.set(true);
                        TabletUx(inner).open_radial_from_handle();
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
            let dist = dx.hypot(dy);
            if dist >= DRAG_SLOP_PX {
                ux.0.drag_moved.set(true);
                ux.cancel_hold_timer();
            } else {
                return;
            }
            let (sw, sh) = monitor_size(&ux.0.window).unwrap_or((1472, 920));
            let (start_x, start_y) = ux.0.drag_origin.get();
            if is_orb {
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
            } else {
                let side = ux.0.cfg.borrow().persistent.side;
                let inward = match side {
                    HandAnchor::Left => dx,
                    HandAnchor::Right => -dx,
                };
                if inward >= EDGE_PULL_OPEN_PX && !ux.0.radial_open.get() {
                    ux.0.hold_opened.set(true);
                    ux.open_radial_from_handle();
                    return;
                }
                let avail_y = f64::from((sh - PILL_HIT_H - MARGIN_TOP - MARGIN_BOTTOM).max(1));
                let next_y = (start_y + dy / avail_y).clamp(0.15, 0.88);
                ux.0.cfg.borrow_mut().persistent.y_ratio = next_y;
                ux.sync_layout();
                ux.schedule_save();
            }
        });

        let weak_end = Rc::downgrade(&self.0);
        drag.connect_drag_end(move |_, _, _| {
            let Some(inner) = weak_end.upgrade() else {
                return;
            };
            let ux = TabletUx(inner);
            ux.cancel_hold_timer();
            if !ux.0.drag_moved.get() && !ux.0.hold_opened.get() {
                if ux.0.radial_open.get() {
                    ux.close_radial();
                } else {
                    ux.open_radial_from_handle();
                }
            }
        });

        let weak_cancel = Rc::downgrade(&self.0);
        drag.connect_cancel(move |_, _| {
            if let Some(inner) = weak_cancel.upgrade() {
                let ux = TabletUx(inner);
                ux.cancel_hold_timer();
                ux.0.drag_moved.set(false);
                ux.0.hold_opened.set(false);
            }
        });

        widget.add_controller(drag);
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

    fn open_radial_from_handle(&self) {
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
            (cfg.persistent.side, (f64::from(sh) * cfg.persistent.y_ratio).round() as i32)
        };
        self.open_radial_at(side, y_px);
    }

    fn open_radial_at(&self, side: HandAnchor, y_px: i32) {
        if self.0.clipboard.action_locked() {
            return;
        }
        self.0.radial_anchor.set((side, y_px));
        self.0.radial_open.set(true);
        self.rebuild_radial_items();
        self.sync_layout();
    }

    fn close_radial(&self) {
        self.0.radial_open.set(false);
        self.sync_layout();
    }

    fn rebuild_radial_items(&self) {
        let inner = &self.0;
        let flow = &inner.radial_ui.flow;
        while let Some(child) = flow.first_child() {
            flow.remove(&child);
        }
        let (morph, items): (PersistentMorph, Vec<ShortcutItem>) = {
            let cfg = inner.cfg.borrow();
            (cfg.persistent.morph, cfg.persistent.radial_items.clone())
        };
        inner.radial_ui.morph_btn.set_label(match morph {
            PersistentMorph::EdgePill => "切换悬浮球",
            PersistentMorph::FloatingOrb | PersistentMorph::Hidden => "切换贴边胶囊",
        });

        for item in items {
            let vbox = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(2)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .build();
            let lbl = gtk::Label::builder()
                .label(&item.label)
                .css_classes(["tablet-ux-radial-label"])
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            vbox.append(&lbl);
            if let Some(hint) = &item.hint
                && !hint.is_empty()
            {
                let h = gtk::Label::builder()
                    .label(hint)
                    .css_classes(["tablet-ux-radial-hint"])
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .build();
                vbox.append(&h);
            }
            let btn = gtk::Button::builder()
                .child(&vbox)
                .css_classes(["tablet-ux-radial-item"])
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
            flow.insert(&btn, -1);
        }
    }

    fn sync_layout(&self) {
        let inner = &self.0;
        if inner.clipboard.action_locked() {
            inner.pill_hit.set_visible(false);
            inner.orb_btn.set_visible(false);
            inner.radial_ui.container.set_visible(false);
            inner.handle_rect.set(None);
            inner.radial_rect.set(None);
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
            let (anchor_side, anchor_y) = inner.radial_anchor.get();
            let rr = compute_radial_rect((sw, sh), anchor_side, anchor_y);
            inner.radial_ui.container.set_size_request(rr.w, rr.h);
            inner
                .canvas
                .move_(&inner.radial_ui.container, f64::from(rr.x), f64::from(rr.y));
            inner.radial_ui.container.set_visible(true);
            inner.radial_rect.set(Some(rr));
        } else {
            inner.radial_ui.container.set_visible(false);
            inner.radial_rect.set(None);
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
            if inner.radial_open.get() {
                // Full screen accepts taps while radial fan is open so outside taps dismiss it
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
        // 1. Validate & hot-reload tablet-ux.toml (keep last-good on error)
        if let Some(path) = tablet_ux_config_path() {
            match fs::read_to_string(&path) {
                Ok(content) => match TabletUxConfig::parse_str(&content) {
                    Ok(new_cfg) => {
                        if let Some(id) = self.0.save_timer.take() {
                            id.remove();
                        }
                        self.0.save_dirty.set(false);
                        let changed = *self.0.cfg.borrow() != new_cfg;
                        self.0.cfg.replace(new_cfg.clone());
                        self.0.last_toml_error.replace(None);
                        if changed {
                            if let Some(osk) = self.0.osk.as_ref() {
                                osk.reload_tablet_config(new_cfg);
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
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .css_classes(["tablet-ux-radial"])
        .visible(false)
        .build();
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let title = gtk::Label::builder()
        .label("✦ 快捷工作流")
        .css_classes(["osk-wing-title"])
        .xalign(0.0)
        .hexpand(true)
        .build();
    let morph_btn = gtk::Button::builder()
        .label("切换悬浮球")
        .css_classes(["osk-tuner-seg"])
        .focusable(false)
        .build();
    let close_btn = gtk::Button::builder()
        .label("✕")
        .css_classes(["osk-tuner-seg"])
        .focusable(false)
        .build();
    header.append(&title);
    header.append(&morph_btn);
    header.append(&close_btn);
    container.append(&header);

    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .homogeneous(true)
        .min_children_per_line(2)
        .max_children_per_line(2)
        .row_spacing(6)
        .column_spacing(6)
        .vexpand(true)
        .build();
    container.append(&flow);

    RadialUi {
        container,
        morph_btn,
        close_btn,
        flow,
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
}

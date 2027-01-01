// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Declarative TB375FC Tablet UX v2 configuration (`~/.config/buntos/tablet-ux.toml`).
//!
//! Shared single source of truth between the on-keyboard live tuning drawer (`🎛️`) and
//! the tablet AI agent (hot-reloaded with zero polling via `gio::FileMonitor`).
//!
//! Physical calibration for Lenovo Xiaoxin Pad Pro 12.7 2025 (TB375FC):
//! - Panel: 273.56 mm × 170.97 mm, logical resolution 1472 × 920 (`scale = 2.0`)
//! - Conversion: `5.3809 logical_px / mm`

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use bunt_keyboard::OskMode;
use serde::{Deserialize, Serialize};

/// TB375FC logical pixels per physical millimeter (`1472 / 273.56`).
pub const PX_PER_MM: f64 = 5.3809;

pub const MIN_WIDTH_MM: f64 = 58.0;
pub const MAX_WIDTH_MM: f64 = 92.0;
pub const DEFAULT_PROTO_B_WIDTH_MM: f64 = 72.0;
pub const DEFAULT_PROTO_C_WING_MM: f64 = 56.0;

pub const MIN_ROW_HEIGHT_PX: i32 = 34;
pub const MAX_ROW_HEIGHT_PX: i32 = 50;
pub const DEFAULT_ROW_HEIGHT_PX: i32 = 42;

pub const MIN_PALM_GUARD_MM: f64 = 0.0;
pub const MAX_PALM_GUARD_MM: f64 = 14.0;
pub const DEFAULT_PALM_GUARD_MM: f64 = 10.0;

pub const MIN_JOYSTICK_HZ: f64 = 8.0;
pub const MAX_JOYSTICK_HZ: f64 = 26.0;
pub const DEFAULT_JOYSTICK_HZ: f64 = 18.0;

pub const MIN_OPACITY: f64 = 0.55;
pub const MAX_OPACITY: f64 = 0.98;
pub const DEFAULT_OPACITY: f64 = 0.94;

pub const DEFAULT_SCRIPT_TIMEOUT_SEC: u32 = 15;
pub const MAX_SCRIPT_TIMEOUT_SEC: u32 = 60;

/// Built-in keyboard prototype presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrototypePreset {
    /// Prototype B (Default): 72 mm Palm-Buffer Mirrored Pod (outer 0–14 mm palm-guard column).
    #[default]
    ProtoB,
    /// Prototype A: 68 mm Compact ThumbPod (joystick in inner bottom corner).
    ProtoA,
    /// Prototype C: 56 mm × 2 Dual Bezel-Hugged Split Wings with transparent center passthrough.
    ProtoC,
    /// Classic full-width bottom docked keyboard.
    Docked,
}

impl PrototypePreset {
    pub fn to_osk_mode(self) -> OskMode {
        match self {
            Self::ProtoB | Self::ProtoA => OskMode::Floating,
            Self::ProtoC => OskMode::Split,
            Self::Docked => OskMode::Docked,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::ProtoB => Self::ProtoA,
            Self::ProtoA => Self::ProtoC,
            Self::ProtoC => Self::Docked,
            Self::Docked => Self::ProtoB,
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::ProtoB => "B·护掌",
            Self::ProtoA => "A·单手",
            Self::ProtoC => "C·双手",
            Self::Docked => "经典底栏",
        }
    }

    /// Compact label for the keyboard top toolbar so the pod fits within 312px minimum width.
    pub fn toolbar_label(self) -> &'static str {
        match self {
            Self::ProtoB => "B",
            Self::ProtoA => "A",
            Self::ProtoC => "C",
            Self::Docked => "▬",
        }
    }
}

/// Direction of the zero-shift satellite shortcut wing relative to the anchored main keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WingDirection {
    /// Automatically picks Inner (toward screen center) if space allows, else Top, else Bottom.
    #[default]
    Auto,
    /// Toward the screen center (opposite the anchored bezel edge).
    Inner,
    Top,
    Bottom,
    Left,
    Right,
}

impl WingDirection {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Inner => "内侧",
            Self::Top => "上方",
            Self::Bottom => "下方",
            Self::Left => "左侧",
            Self::Right => "右侧",
        }
    }
}

/// Anchored hand side for one-handed pods (Prototype B / Prototype A).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandAnchor {
    Left,
    #[default]
    Right,
}

impl HandAnchor {
    pub fn toggled(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

/// Visual morphology of the persistent workflow launcher control.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistentMorph {
    /// 6×72 px low-profile bezel pill (default).
    #[default]
    EdgePill,
    /// 44 px draggable floating orb.
    FloatingOrb,
    Hidden,
}

/// Action executed when tapping a shortcut chip or radial workflow item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShortcutAction {
    /// Modifier + key chord over `bunt_osk_v1::press_chord`.
    Chord { mods: Vec<String>, key: String },
    /// Short text snippet committed over `bunt_osk_v1::commit_text`.
    Text { text: String },
    /// Single key press over `bunt_osk_v1::press`.
    Key { key: String },
    /// Window tiling / maximize / restore over `bunt_osk_v1::window_action`.
    Window { action: String },
    /// Toggle the on-screen keyboard.
    ToggleOsk,
    /// Launch or focus a desktop app by `.desktop` ID.
    Launch { desktop_id: String },
    /// Trigger screenshot tool (`screenshot` action on bunt-shell).
    Screenshot,
    /// Execute a preflight-validated script in `~/.config/buntos/actions.d/<name>`.
    Script {
        name: String,
        #[serde(default)]
        timeout_sec: Option<u32>,
    },
}

/// A single button inside the adaptive shortcut wing or radial workflow fan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutItem {
    pub label: String,
    #[serde(default)]
    pub hint: Option<String>,
    pub action: ShortcutAction,
}

/// Per-app profile defining adaptive shortcuts and optional mode/wing overrides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppProfile {
    /// Substring patterns matched case-insensitively against `FocusContext.app_id`.
    #[serde(default)]
    pub match_app_ids: Vec<String>,
    /// Match any terminal reported by `FocusContext.is_terminal`.
    #[serde(default)]
    pub match_terminal: bool,
    /// Optional prototype mode override when this app is focused.
    #[serde(default)]
    pub preferred_mode: Option<PrototypePreset>,
    /// Optional satellite wing direction override when this app is focused.
    #[serde(default)]
    pub preferred_wing_direction: Option<WingDirection>,
    /// Shortcut chips displayed in the satellite wing.
    #[serde(default)]
    pub shortcuts: Vec<ShortcutItem>,
}

/// Main keyboard layout & ergonomics parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeyboardUxConfig {
    #[serde(default)]
    pub prototype: PrototypePreset,
    #[serde(default)]
    pub hand: HandAnchor,
    #[serde(default)]
    pub wing_direction: WingDirection,
    #[serde(default = "default_width_mm")]
    pub width_mm: f64,
    #[serde(default = "default_row_height_px")]
    pub row_height_px: i32,
    #[serde(default = "default_palm_guard_mm")]
    pub palm_guard_mm: f64,
    #[serde(default = "default_joystick_hz")]
    pub joystick_max_hz: f64,
    #[serde(default = "default_opacity")]
    pub opacity: f64,
    #[serde(default = "default_true")]
    pub cursor_auto_dodge: bool,
    #[serde(default = "default_true")]
    pub grip_auto_side: bool,
    #[serde(default = "default_true")]
    pub stylus_suppress_osk: bool,
    /// Landscape saved anchor ratio (0.0..=1.0).
    #[serde(default = "default_anchor_x")]
    pub landscape_anchor_x: f64,
    #[serde(default = "default_anchor_y")]
    pub landscape_anchor_y: f64,
    /// Portrait saved anchor ratio (0.0..=1.0).
    #[serde(default = "default_anchor_x")]
    pub portrait_anchor_x: f64,
    #[serde(default = "default_anchor_y")]
    pub portrait_anchor_y: f64,
}

impl Default for KeyboardUxConfig {
    fn default() -> Self {
        Self {
            prototype: PrototypePreset::ProtoB,
            hand: HandAnchor::Right,
            wing_direction: WingDirection::Auto,
            width_mm: DEFAULT_PROTO_B_WIDTH_MM,
            row_height_px: DEFAULT_ROW_HEIGHT_PX,
            palm_guard_mm: DEFAULT_PALM_GUARD_MM,
            joystick_max_hz: DEFAULT_JOYSTICK_HZ,
            opacity: DEFAULT_OPACITY,
            cursor_auto_dodge: true,
            grip_auto_side: true,
            stylus_suppress_osk: true,
            landscape_anchor_x: default_anchor_x(),
            landscape_anchor_y: default_anchor_y(),
            portrait_anchor_x: default_anchor_x(),
            portrait_anchor_y: default_anchor_y(),
        }
    }
}

impl KeyboardUxConfig {
    pub fn sanitized(mut self) -> Self {
        self.width_mm = clamp_finite(self.width_mm, MIN_WIDTH_MM, MAX_WIDTH_MM, DEFAULT_PROTO_B_WIDTH_MM);
        self.row_height_px = self.row_height_px.clamp(MIN_ROW_HEIGHT_PX, MAX_ROW_HEIGHT_PX);
        self.palm_guard_mm = clamp_finite(
            self.palm_guard_mm,
            MIN_PALM_GUARD_MM,
            MAX_PALM_GUARD_MM,
            DEFAULT_PALM_GUARD_MM,
        );
        self.joystick_max_hz = clamp_finite(
            self.joystick_max_hz,
            MIN_JOYSTICK_HZ,
            MAX_JOYSTICK_HZ,
            DEFAULT_JOYSTICK_HZ,
        );
        self.opacity = clamp_finite(self.opacity, MIN_OPACITY, MAX_OPACITY, DEFAULT_OPACITY);
        self.landscape_anchor_x = clamp_finite(self.landscape_anchor_x, 0.0, 1.0, default_anchor_x());
        self.landscape_anchor_y = clamp_finite(self.landscape_anchor_y, 0.0, 1.0, default_anchor_y());
        self.portrait_anchor_x = clamp_finite(self.portrait_anchor_x, 0.0, 1.0, default_anchor_x());
        self.portrait_anchor_y = clamp_finite(self.portrait_anchor_y, 0.0, 1.0, default_anchor_y());
        self
    }

    /// Physical pod width in logical pixels on TB375FC, clamped to screen bounds.
    pub fn pod_width_px(&self, screen_w: i32) -> i32 {
        let mm = match self.prototype {
            PrototypePreset::ProtoB | PrototypePreset::ProtoA => self.width_mm,
            PrototypePreset::ProtoC => DEFAULT_PROTO_C_WING_MM * 2.0 + 48.0,
            PrototypePreset::Docked => return screen_w.max(320),
        };
        let raw = (mm * PX_PER_MM).round() as i32;
        let max_w = (screen_w - 24).max(300);
        raw.clamp(300, max_w)
    }

    /// Prototype B palm-guard column width in logical pixels (0 for other prototypes).
    pub fn palm_guard_px(&self) -> i32 {
        if self.prototype == PrototypePreset::ProtoB {
            (self.palm_guard_mm * PX_PER_MM).round().clamp(0.0, 76.0) as i32
        } else {
            0
        }
    }
}

/// Persistent Edge Pill ↔ Floating Orb configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistentControlConfig {
    #[serde(default)]
    pub morph: PersistentMorph,
    #[serde(default)]
    pub side: HandAnchor,
    /// Vertical position ratio (0.15..=0.88) along the edge.
    #[serde(default = "default_pill_y_ratio")]
    pub y_ratio: f64,
    /// Floating orb X ratio (0.04..=0.96).
    #[serde(default = "default_orb_x_ratio")]
    pub orb_x_ratio: f64,
    /// Hold duration in milliseconds before radial fan opens (default 180 ms).
    #[serde(default = "default_hold_ms")]
    pub hold_ms: u32,
    #[serde(default = "default_radial_items")]
    pub radial_items: Vec<ShortcutItem>,
}

impl Default for PersistentControlConfig {
    fn default() -> Self {
        Self {
            morph: PersistentMorph::EdgePill,
            side: HandAnchor::Right,
            y_ratio: default_pill_y_ratio(),
            orb_x_ratio: default_orb_x_ratio(),
            hold_ms: default_hold_ms(),
            radial_items: default_radial_items(),
        }
    }
}

impl PersistentControlConfig {
    pub fn sanitized(mut self) -> Self {
        self.y_ratio = clamp_finite(self.y_ratio, 0.15, 0.88, default_pill_y_ratio());
        self.orb_x_ratio = clamp_finite(self.orb_x_ratio, 0.04, 0.96, default_orb_x_ratio());
        self.hold_ms = self.hold_ms.clamp(100, 600);
        if self.radial_items.is_empty() {
            self.radial_items = default_radial_items();
        } else if self.radial_items.len() > 8 {
            self.radial_items.truncate(8);
        }
        self
    }
}

/// Top-level `~/.config/buntos/tablet-ux.toml` document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabletUxConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub keyboard: KeyboardUxConfig,
    #[serde(default)]
    pub persistent: PersistentControlConfig,
    #[serde(default = "default_app_profiles")]
    pub profiles: BTreeMap<String, AppProfile>,
}

impl Default for TabletUxConfig {
    fn default() -> Self {
        Self {
            schema_version: default_schema_version(),
            keyboard: KeyboardUxConfig::default(),
            persistent: PersistentControlConfig::default(),
            profiles: default_app_profiles(),
        }
    }
}

impl TabletUxConfig {
    pub fn sanitized(mut self) -> Self {
        if self.schema_version == 0 {
            self.schema_version = default_schema_version();
        }
        self.keyboard = self.keyboard.sanitized();
        self.persistent = self.persistent.sanitized();
        if self.profiles.is_empty() {
            self.profiles = default_app_profiles();
        }
        self
    }

    /// Resolve the active app profile for a focused window's `(app_id, is_terminal)`.
    pub fn match_profile(&self, app_id: &str, is_terminal: bool) -> (&str, &AppProfile) {
        let lower = app_id.to_ascii_lowercase();
        if !lower.is_empty() {
            for (name, profile) in &self.profiles {
                if profile
                    .match_app_ids
                    .iter()
                    .any(|pat| !pat.is_empty() && lower.contains(&pat.to_ascii_lowercase()))
                {
                    return (name.as_str(), profile);
                }
            }
        }
        if is_terminal {
            for (name, profile) in &self.profiles {
                if profile.match_terminal {
                    return (name.as_str(), profile);
                }
            }
        }
        if let Some((name, profile)) = self.profiles.get_key_value("default") {
            return (name.as_str(), profile);
        }
        self.profiles
            .iter()
            .next()
            .map(|(k, v)| (k.as_str(), v))
            .expect("profiles is never empty after sanitization")
    }

    /// Parse and validate TOML text, returning an error message if malformed.
    pub fn parse_str(content: &str) -> Result<Self, String> {
        let parsed = toml::from_str::<Self>(content).map_err(|e| format!("TOML 解析失败: {e}"))?;
        if parsed.schema_version > 2 {
            return Err(format!(
                "不支持的 schema_version: {} (最大支持 2)",
                parsed.schema_version
            ));
        }
        Ok(parsed.sanitized())
    }

    pub fn load() -> Self {
        tablet_ux_config_path()
            .map(|p| Self::load_from(&p))
            .unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse_str(&content).unwrap_or_default()
    }

    /// Load config strictly: returns `Ok(Self::default())` ONLY when the file does not exist,
    /// and returns `Err` on I/O errors or malformed TOML so section saves never clobber user data.
    pub fn load_or_default_if_missing(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(content) => Self::parse_str(&content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!("读取配置失败: {err}")),
        }
    }

    #[allow(dead_code)]
    pub fn save(&self) {
        let Some(path) = tablet_ux_config_path() else {
            return;
        };
        if let Err(err) = self.save_to(&path) {
            eprintln!(
                "bunt-shell: failed to save tablet-ux config {}: {err}",
                path.display()
            );
        }
    }

    pub fn save_keyboard_section_to(&self, path: &Path) -> Result<(), String> {
        let mut merged = Self::load_or_default_if_missing(path)?;
        merged.keyboard = self.keyboard.clone();
        merged
            .save_to(path)
            .map_err(|err| format!("写入配置失败: {err}"))
    }

    pub fn save_persistent_section_to(&self, path: &Path) -> Result<(), String> {
        let mut merged = Self::load_or_default_if_missing(path)?;
        merged.persistent = self.persistent.clone();
        merged
            .save_to(path)
            .map_err(|err| format!("写入配置失败: {err}"))
    }

    /// Atomically persist only the `[keyboard]` section on top of the latest on-disk file,
    /// refusing to overwrite if the existing file is unreadable or malformed TOML.
    pub fn save_keyboard_section(&self) {
        let Some(path) = tablet_ux_config_path() else {
            return;
        };
        if let Err(err) = self.save_keyboard_section_to(&path) {
            eprintln!(
                "bunt-shell: skipped saving keyboard section {} to protect existing file: {err}",
                path.display()
            );
        }
    }

    /// Atomically persist only the `[persistent]` section on top of the latest on-disk file,
    /// refusing to overwrite if the existing file is unreadable or malformed TOML.
    pub fn save_persistent_section(&self) {
        let Some(path) = tablet_ux_config_path() else {
            return;
        };
        if let Err(err) = self.save_persistent_section_to(&path) {
            eprintln!(
                "bunt-shell: skipped saving persistent section {} to protect existing file: {err}",
                path.display()
            );
        }
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let clean = self.clone().sanitized();
        let serialized = toml::to_string_pretty(&clean)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("toml.tmp.{}.{seq}", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let write_result = (|| -> std::io::Result<()> {
            file.write_all(serialized.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        if let Some(parent) = path.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

pub fn config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("buntos"));
    }
    let home = std::env::var("HOME").ok().filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".config").join("buntos"))
}

pub fn tablet_ux_config_path() -> Option<PathBuf> {
    Some(config_dir()?.join("tablet-ux.toml"))
}

pub fn tablet_ux_css_path() -> Option<PathBuf> {
    Some(config_dir()?.join("tablet-ux.css"))
}

pub fn tablet_ux_actions_dir() -> Option<PathBuf> {
    Some(config_dir()?.join("actions.d"))
}

pub fn tablet_ux_status_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("buntos").join("tablet-ux-status.json"));
    }
    let home = std::env::var("HOME").ok().filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("buntos")
            .join("tablet-ux-status.json"),
    )
}

fn clamp_finite(val: f64, min: f64, max: f64, fallback: f64) -> f64 {
    if val.is_finite() {
        val.clamp(min, max)
    } else {
        fallback
    }
}

fn default_schema_version() -> u32 {
    1
}
fn default_width_mm() -> f64 {
    DEFAULT_PROTO_B_WIDTH_MM
}
fn default_row_height_px() -> i32 {
    DEFAULT_ROW_HEIGHT_PX
}
fn default_palm_guard_mm() -> f64 {
    DEFAULT_PALM_GUARD_MM
}
fn default_joystick_hz() -> f64 {
    DEFAULT_JOYSTICK_HZ
}
fn default_opacity() -> f64 {
    DEFAULT_OPACITY
}
fn default_true() -> bool {
    true
}
fn default_anchor_x() -> f64 {
    0.96
}
fn default_anchor_y() -> f64 {
    0.92
}
fn default_pill_y_ratio() -> f64 {
    0.66
}
fn default_orb_x_ratio() -> f64 {
    0.94
}
fn default_hold_ms() -> u32 {
    180
}

fn chord(label: &str, hint: &str, mods: &[&str], key: &str) -> ShortcutItem {
    ShortcutItem {
        label: label.to_string(),
        hint: Some(hint.to_string()),
        action: ShortcutAction::Chord {
            mods: mods.iter().map(|m| (*m).to_string()).collect(),
            key: key.to_string(),
        },
    }
}

fn text_chip(label: &str, text: &str) -> ShortcutItem {
    ShortcutItem {
        label: label.to_string(),
        hint: None,
        action: ShortcutAction::Text {
            text: text.to_string(),
        },
    }
}

fn key_chip(label: &str, key: &str) -> ShortcutItem {
    ShortcutItem {
        label: label.to_string(),
        hint: None,
        action: ShortcutAction::Key {
            key: key.to_string(),
        },
    }
}

/// Default 6-item radial workflow fan preset for the persistent Edge Pill / Floating Orb.
pub fn default_radial_items() -> Vec<ShortcutItem> {
    vec![
        ShortcutItem {
            label: "单手键盘".to_string(),
            hint: Some("呼出/收起".to_string()),
            action: ShortcutAction::ToggleOsk,
        },
        ShortcutItem {
            label: "AI 终端".to_string(),
            hint: Some("Foot".to_string()),
            action: ShortcutAction::Launch {
                desktop_id: "foot.desktop".to_string(),
            },
        },
        ShortcutItem {
            label: "贴左半屏".to_string(),
            hint: Some("窗口左半".to_string()),
            action: ShortcutAction::Window {
                action: "tile_left".to_string(),
            },
        },
        ShortcutItem {
            label: "贴右半屏".to_string(),
            hint: Some("窗口右半".to_string()),
            action: ShortcutAction::Window {
                action: "tile_right".to_string(),
            },
        },
        ShortcutItem {
            label: "截图钉屏".to_string(),
            hint: Some("⇧⌘5".to_string()),
            action: ShortcutAction::Screenshot,
        },
        ShortcutItem {
            label: "最大化".to_string(),
            hint: Some("窗口切换".to_string()),
            action: ShortcutAction::Window {
                action: "maximize".to_string(),
            },
        },
    ]
}

/// Built-in adaptive shortcut profiles for terminal, editor, browser, chat, and general apps.
pub fn default_app_profiles() -> BTreeMap<String, AppProfile> {
    let mut map = BTreeMap::new();
    map.insert(
        "terminal".to_string(),
        AppProfile {
            match_app_ids: vec![
                "foot".to_string(),
                "kitty".to_string(),
                "alacritty".to_string(),
                "wezterm".to_string(),
                "terminal".to_string(),
            ],
            match_terminal: true,
            preferred_mode: None,
            preferred_wing_direction: Some(WingDirection::Inner),
            shortcuts: vec![
                chord("中断", "^C", &["ctrl"], "c"),
                chord("清屏", "^L", &["ctrl"], "l"),
                chord("搜索历史", "^R", &["ctrl"], "r"),
                chord("后台", "^Z", &["ctrl"], "z"),
                chord("复制", "⇧^C", &["ctrl", "shift"], "c"),
                chord("粘贴", "⇧^V", &["ctrl", "shift"], "v"),
                key_chip("Esc", "Escape"),
                key_chip("Tab", "Tab"),
                text_chip("git st", "git status"),
                text_chip("| ", "| "),
            ],
        },
    );
    map.insert(
        "editor".to_string(),
        AppProfile {
            match_app_ids: vec![
                "code".to_string(),
                "cursor".to_string(),
                "zed".to_string(),
                "obsidian".to_string(),
                "neovide".to_string(),
            ],
            match_terminal: false,
            preferred_mode: None,
            preferred_wing_direction: Some(WingDirection::Top),
            shortcuts: vec![
                chord("保存", "^S", &["ctrl"], "s"),
                chord("撤销", "^Z", &["ctrl"], "z"),
                chord("重做", "^Y", &["ctrl"], "y"),
                chord("命令板", "⇧^P", &["ctrl", "shift"], "p"),
                chord("注释", "^/", &["ctrl"], "slash"),
                chord("查找", "^F", &["ctrl"], "f"),
                text_chip("{}", "{}"),
                text_chip("=>", "=> "),
            ],
        },
    );
    map.insert(
        "browser".to_string(),
        AppProfile {
            match_app_ids: vec![
                "chromium".to_string(),
                "chrome".to_string(),
                "firefox".to_string(),
                "brave".to_string(),
                "epiphany".to_string(),
            ],
            match_terminal: false,
            preferred_mode: None,
            preferred_wing_direction: Some(WingDirection::Inner),
            shortcuts: vec![
                chord("地址栏", "^L", &["ctrl"], "l"),
                chord("新标签", "^T", &["ctrl"], "t"),
                chord("关标签", "^W", &["ctrl"], "w"),
                chord("恢复标签", "⇧^T", &["ctrl", "shift"], "t"),
                chord("刷新", "^R", &["ctrl"], "r"),
                chord("页内查找", "^F", &["ctrl"], "f"),
            ],
        },
    );
    map.insert(
        "chat".to_string(),
        AppProfile {
            match_app_ids: vec![
                "wechat".to_string(),
                "telegram".to_string(),
                "slack".to_string(),
                "discord".to_string(),
                "element".to_string(),
            ],
            match_terminal: false,
            preferred_mode: None,
            preferred_wing_direction: Some(WingDirection::Top),
            shortcuts: vec![
                chord("换行", "⇧↵", &["shift"], "Return"),
                chord("复制", "^C", &["ctrl"], "c"),
                chord("粘贴", "^V", &["ctrl"], "v"),
                chord("全选", "^A", &["ctrl"], "a"),
                chord("撤销", "^Z", &["ctrl"], "z"),
                chord("搜索", "^F", &["ctrl"], "f"),
            ],
        },
    );
    map.insert(
        "default".to_string(),
        AppProfile {
            match_app_ids: vec![],
            match_terminal: false,
            preferred_mode: None,
            preferred_wing_direction: None,
            shortcuts: vec![
                chord("全选", "^A", &["ctrl"], "a"),
                chord("复制", "^C", &["ctrl"], "c"),
                chord("粘贴", "^V", &["ctrl"], "v"),
                chord("撤销", "^Z", &["ctrl"], "z"),
                chord("保存", "^S", &["ctrl"], "s"),
                chord("查找", "^F", &["ctrl"], "f"),
            ],
        },
    );
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_tb375fc_spec_and_roundtrip_atomically() {
        let dir = std::env::temp_dir().join(format!("buntos-tablet-ux-test-{}", std::process::id()));
        let path = dir.join("tablet-ux.toml");
        let _ = fs::remove_dir_all(&dir);

        let cfg = TabletUxConfig::default();
        assert_eq!(cfg.keyboard.prototype, PrototypePreset::ProtoB);
        assert_eq!(cfg.keyboard.width_mm, 72.0);
        assert_eq!(cfg.keyboard.pod_width_px(1472), 387);
        assert_eq!(cfg.keyboard.palm_guard_px(), 54);
        assert_eq!(cfg.persistent.radial_items.len(), 6);

        cfg.save_to(&path).unwrap();
        let loaded = TabletUxConfig::load_from(&path);
        assert_eq!(loaded, cfg);

        // Corrupt TOML on disk must NOT be clobbered by section saves
        let corrupt = "schema_version = 1\n[keyboard\n";
        fs::write(&path, corrupt).unwrap();
        assert!(cfg.save_keyboard_section_to(&path).is_err());
        assert!(cfg.save_persistent_section_to(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), corrupt);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn out_of_range_values_are_clamped_safely() {
        let raw = r#"
schema_version = 1
[keyboard]
prototype = "proto_b"
width_mm = 999.0
row_height_px = 5
palm_guard_mm = 50.0
joystick_max_hz = 120.0
opacity = 0.1
"#;
        let cfg = TabletUxConfig::parse_str(raw).unwrap();
        assert_eq!(cfg.keyboard.width_mm, MAX_WIDTH_MM);
        assert_eq!(cfg.keyboard.row_height_px, MIN_ROW_HEIGHT_PX);
        assert_eq!(cfg.keyboard.palm_guard_mm, MAX_PALM_GUARD_MM);
        assert_eq!(cfg.keyboard.joystick_max_hz, MAX_JOYSTICK_HZ);
        assert_eq!(cfg.keyboard.opacity, MIN_OPACITY);
    }

    #[test]
    fn app_profile_matching_prefers_explicit_app_id_then_terminal_then_default() {
        let cfg = TabletUxConfig::default();
        assert_eq!(cfg.match_profile("code-oss", false).0, "editor");
        assert_eq!(cfg.match_profile("org.chromium.Chromium", false).0, "browser");
        assert_eq!(cfg.match_profile("wechat", false).0, "chat");
        assert_eq!(cfg.match_profile("unknown-term", true).0, "terminal");
        assert_eq!(cfg.match_profile("unknown-app", false).0, "default");
    }

    #[test]
    fn unsupported_schema_version_fails_validation() {
        let err = TabletUxConfig::parse_str("schema_version = 99\n").unwrap_err();
        assert!(err.contains("schema_version"));
    }
}

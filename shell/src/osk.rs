// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 화면 키보드 창 (bunt-osk, 설계안 5.1·5.2절 + TB375FC Tablet UX v2).
//!
//! - **Zero-Shift Fixed-Anchor**: 主键盘实体锚定于固定全屏透明 `Layer::Overlay` 表面的 `(anchor_x, anchor_y)`；
//!   展开/折叠外挂快捷翼 (`⚡`) 或实时形态调节抽屉 (`🎛`) 时，主键盘位移严格为 `0 px`。
//! - **4 Built-In Modes**: Prototype B (默认 72 mm 护掌单手舱) / Prototype A (68 mm 紧凑单手舱) /
//!   Prototype C (56 mm × 2 双手贴边分体，中央走廊直透) / Classic Docked (经典全宽底栏)。
//! - **Adaptive Satellite Wing & Live Tuner**: 随 `FocusContext` (`app_id`, `is_terminal`, `is_secret`) 自动切换
//!   快捷按钮组，所有调节项原子持久化至 `~/.config/buntos/tablet-ux.toml`，与平板 AI Agent 共享单一真源。

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use bunt_i18n::Translations;
use bunt_keyboard::{
    BAR_HEIGHT, Candidates, ChordModifiers, Commands, CompositorKeyboard, EdgePullKind, EdgeSide,
    GripSide, HandSide, InputMode, KeySink, Keyboard, OskMode, Output, Room, TOOLBAR_HEIGHT,
    TextInputEvent, WindowAction, clamp_scale, mode, next_scale_preset,
    rules::{Decision, Rules},
};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use gtk4_layer_shell::{Edge, Layer, LayerShell};

use crate::{
    clipboard::ClipboardHistory,
    input_source::InputSources,
    tablet_ux_config::{
        DEFAULT_PROTO_B_WIDTH_MM, DEFAULT_SCRIPT_TIMEOUT_SEC, HandAnchor, MAX_JOYSTICK_HZ,
        MAX_OPACITY, MAX_PALM_GUARD_MM, MAX_ROW_HEIGHT_PX, MAX_WIDTH_MM, MIN_JOYSTICK_HZ,
        MIN_OPACITY, MIN_PALM_GUARD_MM, MIN_ROW_HEIGHT_PX, MIN_WIDTH_MM, MonitorMetrics,
        PrototypePreset, ShortcutAction, ShortcutItem, TabletUxConfig, WingDirection,
    },
};

/// 빠른 붙여넣기 칩 최대 표시 글자 수 (한 줄 유지 및 도구 막대 폭 보호)
const QUICK_PASTE_MAX_CHARS: usize = 16;

/// 빠른 붙여넣기 칩 표시 정책 (fail-closed).
#[allow(clippy::too_many_arguments)]
fn quick_paste_eligible(
    text_input_active: bool,
    compositor_eligible: bool,
    commands: Option<Commands>,
    clipboard_enabled: bool,
    locked: bool,
    has_candidates: bool,
    has_preedit: bool,
    is_text_item: bool,
) -> bool {
    let Some(commands) = commands else {
        return false;
    };
    text_input_active
        && compositor_eligible
        && commands.cut
        && commands.copy
        && commands.paste
        && clipboard_enabled
        && !locked
        && !has_candidates
        && !has_preedit
        && is_text_item
}

/// 클립보드 미리 보기를 한 줄 칩 문구로 정리한다 (제어·양방향·비가시 서식 문자 제거 + UTF-8 안전 말줄임)
fn format_quick_paste_chip(preview: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let mut clean = String::new();
    let mut gap = false;
    for c in preview.chars() {
        if matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{115F}'..='\u{1160}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF9}'..='\u{FFFB}'
        ) {
            continue;
        }
        if c.is_whitespace() || c.is_control() {
            gap = !clean.is_empty();
            continue;
        }
        if gap {
            clean.push(' ');
            gap = false;
        }
        clean.push(c);
    }
    if clean.is_empty() {
        return None;
    }
    let count = clean.chars().count();
    let clipped = if count > max_chars {
        let mut s: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    } else {
        clean
    };
    Some(format!("📋 {clipped}"))
}

/// 레이어 이름이자 창의 접근성 이름 (comp/src/osk.rs의 KEYBOARD_NAMESPACE, agent/src/atspi.rs의 KEYBOARD_WINDOW)
const NAMESPACE: &str = "bunt-osk";
const READ_TOUCH: Duration = Duration::from_millis(12);
const READ_POINTER: Duration = Duration::from_millis(150);
const READ_TYPING: Duration = Duration::from_millis(10);
const HIDE_DELAY: Duration = Duration::from_millis(250);
const DIALOG_GAP: i32 = 16;

const FLOATING_MARGIN_X: i32 = 12;
const FLOATING_MARGIN_TOP: i32 = 40;
const FLOATING_MARGIN_BOTTOM: i32 = 12;

/// Satellite shortcut wing & live tuner dimensions (logical px).
const WING_GAP: i32 = 8;
const WING_WIDTH_SIDE: i32 = 184;
const WING_HEIGHT_STACK: i32 = 112;
const TUNER_WIDTH: i32 = 296;
const TUNER_HEIGHT: i32 = 316;

/// Quick one-tap snap positions for the floating keyboard pod (`(x_ratio, y_ratio, Option<HandAnchor>)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuickSnapPreset {
    LeftTop,
    LeftBottom,
    CenterBottom,
    RightBottom,
    RightTop,
}

impl QuickSnapPreset {
    pub(crate) const ALL: [Self; 5] = [
        Self::LeftTop,
        Self::LeftBottom,
        Self::CenterBottom,
        Self::RightBottom,
        Self::RightTop,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::LeftTop => "↖左上",
            Self::LeftBottom => "↙左下",
            Self::CenterBottom => "⬇下中",
            Self::RightBottom => "↘右下",
            Self::RightTop => "↗右上",
        }
    }

    pub(crate) const fn target(self) -> (f64, f64, Option<HandAnchor>) {
        match self {
            Self::LeftTop => (0.02, 0.14, Some(HandAnchor::Left)),
            Self::LeftBottom => (0.02, 0.92, Some(HandAnchor::Left)),
            Self::CenterBottom => (0.50, 0.92, None),
            Self::RightBottom => (0.98, 0.92, Some(HandAnchor::Right)),
            Self::RightTop => (0.98, 0.14, Some(HandAnchor::Right)),
        }
    }

    pub(crate) fn matches(self, xr: f64, yr: f64) -> bool {
        let (tx, ty, _) = self.target();
        (xr - tx).abs() <= 0.12 && (yr - ty).abs() <= 0.16
    }
}

/// Choose the floating keyboard quick-snap target that goes to the active grip side
/// (or avoids an overlapping cursor/touch area when grip is दोनों/unknown).
pub(crate) fn resolve_smart_grip_snap(
    grip: GripSide,
    current_hand: HandAnchor,
    current_yr: f64,
    cursor: Option<(i32, i32, i32, i32)>,
    screen_h: i32,
) -> QuickSnapPreset {
    let hand = match grip {
        GripSide::Left => HandAnchor::Left,
        GripSide::Right => HandAnchor::Right,
        GripSide::Both | GripSide::Unknown => current_hand.toggled(),
    };
    let prefer_top = if let Some((_, cy, _, ch)) = cursor {
        let mid_y = cy + ch.max(16) / 2;
        mid_y > (screen_h.max(320) * 3) / 5
    } else {
        current_yr < 0.42
    };
    match (hand, prefer_top) {
        (HandAnchor::Left, false) => QuickSnapPreset::LeftBottom,
        (HandAnchor::Left, true) => QuickSnapPreset::LeftTop,
        (HandAnchor::Right, false) => QuickSnapPreset::RightBottom,
        (HandAnchor::Right, true) => QuickSnapPreset::RightTop,
    }
}

/// Logical pixel rectangle on the stationary full-screen Layer::Overlay surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    fn intersects(self, other: Self) -> bool {
        self.x < other.x + other.w
            && self.x + self.w > other.x
            && self.y < other.y + other.h
            && self.y + self.h > other.y
    }
}

/// Zero-Shift satellite layout result: `kb` is NEVER moved by opening/closing `wing` or `tuner`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ZeroShiftLayout {
    pub kb: Rect,
    pub wing: Option<Rect>,
    pub tuner: Option<Rect>,
}

/// Resolve the satellite shortcut wing rect around `kb` without shifting `kb` by even 1px.
pub(crate) fn resolve_wing_rect(
    screen: (i32, i32),
    kb: Rect,
    dir: WingDirection,
    hand: HandAnchor,
) -> Rect {
    let (sw, sh) = (screen.0.max(320), screen.1.max(320));
    let inner_dir = match hand {
        HandAnchor::Right => WingDirection::Left,
        HandAnchor::Left => WingDirection::Right,
    };
    let resolved = match dir {
        WingDirection::Inner => inner_dir,
        WingDirection::Auto => {
            let can_top = kb.y - WING_GAP - WING_HEIGHT_STACK >= FLOATING_MARGIN_TOP;
            let can_left = kb.x - WING_GAP - WING_WIDTH_SIDE >= FLOATING_MARGIN_X;
            let can_right = kb.x + kb.w + WING_GAP + WING_WIDTH_SIDE <= sw - FLOATING_MARGIN_X;
            if can_top {
                WingDirection::Top
            } else {
                match inner_dir {
                    WingDirection::Left if can_left => WingDirection::Left,
                    WingDirection::Right if can_right => WingDirection::Right,
                    _ => WingDirection::Bottom,
                }
            }
        }
        explicit => explicit,
    };

    let (w, h, raw_x, raw_y) = match resolved {
        WingDirection::Left => {
            let w = WING_WIDTH_SIDE.min((sw - 2 * FLOATING_MARGIN_X).max(120));
            let h = kb.h.clamp(140, (sh - FLOATING_MARGIN_TOP - FLOATING_MARGIN_BOTTOM).max(140));
            (w, h, kb.x - WING_GAP - w, kb.y + kb.h - h)
        }
        WingDirection::Right => {
            let w = WING_WIDTH_SIDE.min((sw - 2 * FLOATING_MARGIN_X).max(120));
            let h = kb.h.clamp(140, (sh - FLOATING_MARGIN_TOP - FLOATING_MARGIN_BOTTOM).max(140));
            (w, h, kb.x + kb.w + WING_GAP, kb.y + kb.h - h)
        }
        WingDirection::Top => {
            let w = kb.w.clamp(220, (sw - 2 * FLOATING_MARGIN_X).max(220));
            let h = WING_HEIGHT_STACK;
            (w, h, kb.x, kb.y - WING_GAP - h)
        }
        WingDirection::Bottom => {
            let w = kb.w.clamp(220, (sw - 2 * FLOATING_MARGIN_X).max(220));
            let h = WING_HEIGHT_STACK;
            (w, h, kb.x, kb.y + kb.h + WING_GAP)
        }
        WingDirection::Auto | WingDirection::Inner => unreachable!(),
    };

    let max_x = (sw - w - FLOATING_MARGIN_X).max(FLOATING_MARGIN_X);
    let max_y = (sh - h - FLOATING_MARGIN_BOTTOM).max(FLOATING_MARGIN_TOP);
    let candidate = Rect {
        x: raw_x.clamp(FLOATING_MARGIN_X, max_x),
        y: raw_y.clamp(FLOATING_MARGIN_TOP, max_y),
        w,
        h,
    };
    if candidate.intersects(kb) {
        let sw_w = kb.w.clamp(220, (sw - 2 * FLOATING_MARGIN_X).max(220));
        let sw_h = WING_HEIGHT_STACK;
        let sw_max_x = (sw - sw_w - FLOATING_MARGIN_X).max(FLOATING_MARGIN_X);
        let sw_max_y = (sh - sw_h - FLOATING_MARGIN_BOTTOM).max(FLOATING_MARGIN_TOP);
        let top_rect = Rect {
            x: kb.x.clamp(FLOATING_MARGIN_X, sw_max_x),
            y: (kb.y - WING_GAP - sw_h).clamp(FLOATING_MARGIN_TOP, sw_max_y),
            w: sw_w,
            h: sw_h,
        };
        if !top_rect.intersects(kb) {
            return top_rect;
        }
        let bottom_rect = Rect {
            x: kb.x.clamp(FLOATING_MARGIN_X, sw_max_x),
            y: (kb.y + kb.h + WING_GAP).clamp(FLOATING_MARGIN_TOP, sw_max_y),
            w: sw_w,
            h: sw_h,
        };
        if !bottom_rect.intersects(kb) {
            return bottom_rect;
        }
    }
    candidate
}

/// Resolve the collapsible `🎛️` live tuner drawer rect around `kb` without shifting `kb`.
/// Returns `None` if no non-overlapping placement exists on screen so the tuner can never cover
/// the main keyboard or floating candidate strip.
pub(crate) fn resolve_tuner_rect(
    screen: (i32, i32),
    kb: Rect,
    wing: Option<Rect>,
    hand: HandAnchor,
) -> Option<Rect> {
    let (sw, sh) = (screen.0.max(320), screen.1.max(320));
    let w = TUNER_WIDTH.min((sw - 2 * FLOATING_MARGIN_X).max(220));
    let h = TUNER_HEIGHT.min((sh - FLOATING_MARGIN_TOP - FLOATING_MARGIN_BOTTOM).max(200));
    let max_x = (sw - w - FLOATING_MARGIN_X).max(FLOATING_MARGIN_X);
    let max_y = (sh - h - FLOATING_MARGIN_BOTTOM).max(FLOATING_MARGIN_TOP);

    let inner_x = match hand {
        HandAnchor::Right => (kb.x - WING_GAP - w).clamp(FLOATING_MARGIN_X, max_x),
        HandAnchor::Left => (kb.x + kb.w + WING_GAP).clamp(FLOATING_MARGIN_X, max_x),
    };
    let outer_x = match hand {
        HandAnchor::Right => (kb.x + kb.w + WING_GAP).clamp(FLOATING_MARGIN_X, max_x),
        HandAnchor::Left => (kb.x - WING_GAP - w).clamp(FLOATING_MARGIN_X, max_x),
    };
    let opp_x = match hand {
        HandAnchor::Right => FLOATING_MARGIN_X,
        HandAnchor::Left => max_x,
    };
    let same_x = match hand {
        HandAnchor::Right => max_x,
        HandAnchor::Left => FLOATING_MARGIN_X,
    };

    let candidates = [
        // 1. Directly above keyboard / candidate anchor
        Rect {
            x: kb.x.clamp(FLOATING_MARGIN_X, max_x),
            y: (kb.y - WING_GAP - h).clamp(FLOATING_MARGIN_TOP, max_y),
            w,
            h,
        },
        // 2. Inner side of keyboard
        Rect {
            x: inner_x,
            y: (kb.y + kb.h - h).clamp(FLOATING_MARGIN_TOP, max_y),
            w,
            h,
        },
        // 3. Outer side of keyboard (e.g. when user dragged pod away from its preferred edge)
        Rect {
            x: outer_x,
            y: (kb.y + kb.h - h).clamp(FLOATING_MARGIN_TOP, max_y),
            w,
            h,
        },
        // 4. Directly below keyboard
        Rect {
            x: kb.x.clamp(FLOATING_MARGIN_X, max_x),
            y: (kb.y + kb.h + WING_GAP).clamp(FLOATING_MARGIN_TOP, max_y),
            w,
            h,
        },
        // 5. Opposite horizontal edge (top)
        Rect {
            x: opp_x,
            y: FLOATING_MARGIN_TOP,
            w,
            h,
        },
        // 6. Same-side top corner
        Rect {
            x: same_x,
            y: FLOATING_MARGIN_TOP,
            w,
            h,
        },
    ];
    for cand in candidates {
        let hits_wing = wing.is_some_and(|wr| cand.intersects(wr));
        if !hits_wing && !cand.intersects(kb) {
            return Some(cand);
        }
    }
    None
}

/// Compute complete Zero-Shift layout for main keyboard + optional satellite wing + optional tuner.
pub(crate) fn compute_zero_shift_layout(
    screen: (i32, i32),
    kb: Rect,
    wing_open: bool,
    wing_dir: WingDirection,
    tuner_open: bool,
    hand: HandAnchor,
) -> ZeroShiftLayout {
    let mut wing = wing_open.then(|| resolve_wing_rect(screen, kb, wing_dir, hand));
    let mut tuner = tuner_open
        .then(|| resolve_tuner_rect(screen, kb, wing, hand))
        .flatten();
    // When Auto picked Top wing and left no room for an open Tuner, fall back to Inner wing
    // if doing so lets both Wing and Tuner coexist cleanly without overlapping `kb`.
    if wing_open && tuner_open && wing_dir == WingDirection::Auto && tuner.is_none() {
        let inner_wing = resolve_wing_rect(screen, kb, WingDirection::Inner, hand);
        if !inner_wing.intersects(kb)
            && let Some(inner_tuner) = resolve_tuner_rect(screen, kb, Some(inner_wing), hand)
        {
            wing = Some(inner_wing);
            tuner = Some(inner_tuner);
        }
    }
    ZeroShiftLayout { kb, wing, tuner }
}

/// Auto-dodge vertical anchor when the active text cursor rect overlaps the floating keyboard.
pub(crate) fn cursor_dodge_top(
    screen_h: i32,
    kb: Rect,
    cursor: (i32, i32, i32, i32),
) -> i32 {
    let cursor_rect = Rect {
        x: cursor.0,
        y: cursor.1,
        w: cursor.2.max(2),
        h: cursor.3.max(16),
    };
    if !kb.intersects(cursor_rect) {
        return kb.y;
    }
    let gap = 14;
    let max_top = (screen_h - kb.h - FLOATING_MARGIN_BOTTOM).max(FLOATING_MARGIN_TOP);
    let below = cursor_rect.y + cursor_rect.h + gap;
    if below + kb.h <= screen_h - FLOATING_MARGIN_BOTTOM {
        return below.clamp(FLOATING_MARGIN_TOP, max_top);
    }
    let above = cursor_rect.y - gap - kb.h;
    if above >= FLOATING_MARGIN_TOP {
        return above.clamp(FLOATING_MARGIN_TOP, max_top);
    }
    kb.y
}

fn floating_origin(
    screen_w: i32,
    screen_h: i32,
    win_w: i32,
    win_h: i32,
    x_ratio: f64,
    y_ratio: f64,
) -> (i32, i32) {
    let avail_x = (screen_w - win_w - 2 * FLOATING_MARGIN_X).max(0);
    let avail_y = (screen_h - win_h - FLOATING_MARGIN_TOP - FLOATING_MARGIN_BOTTOM).max(0);
    let left = FLOATING_MARGIN_X + (f64::from(avail_x) * x_ratio.clamp(0.0, 1.0)).round() as i32;
    let top = FLOATING_MARGIN_TOP + (f64::from(avail_y) * y_ratio.clamp(0.0, 1.0)).round() as i32;
    (left, top)
}

fn origin_to_ratios(
    screen_w: i32,
    screen_h: i32,
    win_w: i32,
    win_h: i32,
    left: i32,
    top: i32,
) -> (f64, f64) {
    let avail_x = (screen_w - win_w - 2 * FLOATING_MARGIN_X).max(0);
    let avail_y = (screen_h - win_h - FLOATING_MARGIN_TOP - FLOATING_MARGIN_BOTTOM).max(0);
    let xr = if avail_x > 0 {
        (f64::from(left - FLOATING_MARGIN_X) / f64::from(avail_x)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let yr = if avail_y > 0 {
        (f64::from(top - FLOATING_MARGIN_TOP) / f64::from(avail_y)).clamp(0.0, 1.0)
    } else {
        1.0
    };
    (xr, yr)
}

fn apply_floating_drag(
    start_pos: (i32, i32),
    dx: f64,
    dy: f64,
    max_left: i32,
    max_top: i32,
) -> (i32, i32) {
    if !dx.is_finite() || !dy.is_finite() {
        return start_pos;
    }
    let left = (start_pos.0 + dx.round() as i32).clamp(FLOATING_MARGIN_X, max_left);
    let top = (start_pos.1 + dy.round() as i32).clamp(FLOATING_MARGIN_TOP, max_top);
    (left, top)
}

fn compute_resized_scale(start_scale: f64, screen_w: i32, offset_x: f64, offset_y: f64) -> f64 {
    let base_w = (f64::from(screen_w) * 0.62).round().clamp(520.0, 960.0);
    let delta = if offset_x.is_finite() && offset_y.is_finite() {
        (offset_x + offset_y * 0.6) / base_w
    } else {
        0.0
    };
    clamp_scale(clamp_scale(start_scale) + delta)
}

/// Compute Wayland input region rects for the main keyboard (supporting Split center passthrough)
/// plus any visible Zero-Shift satellite wing and live tuner drawer.
#[allow(clippy::too_many_arguments)]
/// Expand the satellite collision rect upward by `BAR_HEIGHT` when Floating on-demand candidates
/// are visible so Top Wing / Live Tuner never cover or intercept candidate taps (main keyboard
/// anchor itself stays strictly stationary — 0 px shift).
pub(crate) fn satellite_anchor_rect(
    kb_panel_rect: Rect,
    mode: OskMode,
    floating_candidates: bool,
) -> Rect {
    if mode == OskMode::Floating && floating_candidates {
        let new_y = (kb_panel_rect.y - BAR_HEIGHT).max(0);
        let added = kb_panel_rect.y - new_y;
        Rect {
            x: kb_panel_rect.x,
            y: new_y,
            w: kb_panel_rect.w,
            h: kb_panel_rect.h + added,
        }
    } else {
        kb_panel_rect
    }
}

fn input_rects(
    mode: OskMode,
    dx: i32,
    dy: i32,
    room: i32,
    width: i32,
    panel: i32,
    split_gap: Option<(f64, f64)>,
    candidates_expanded: bool,
    sheet_top: i32,
    floating_candidates: bool,
    wing: Option<Rect>,
    tuner: Option<Rect>,
) -> Vec<(i32, i32, i32, i32)> {
    let mut rects = Vec::with_capacity(7);
    if width > 0 && panel > 0 {
        let y = dy + room;
        if mode == OskMode::Floating && floating_candidates && room >= BAR_HEIGHT {
            rects.push((dx, y - BAR_HEIGHT, width, BAR_HEIGHT));
        }
        if mode == OskMode::Split
            && let Some((gap_start, gap_end)) = split_gap
        {
            let left_w = (f64::from(width) * gap_start.clamp(0.0, 1.0)).floor() as i32;
            let right_x = (f64::from(width) * gap_end.clamp(0.0, 1.0)).ceil() as i32;
            let right_w = (width - right_x).max(0);
            if candidates_expanded {
                let strip_h = sheet_top.clamp(0, panel);
                let sheet_h = panel - strip_h;
                if strip_h > 0 {
                    if left_w > 0 {
                        rects.push((dx, y, left_w, strip_h));
                    }
                    if right_w > 0 {
                        rects.push((dx + right_x, y, right_w, strip_h));
                    }
                    if left_w < 120 {
                        rects.push((dx, y, width, TOOLBAR_HEIGHT.min(strip_h)));
                    }
                }
                if sheet_h > 0 {
                    rects.push((dx, y + strip_h, width, sheet_h));
                }
            } else {
                if left_w > 0 {
                    rects.push((dx, y, left_w, panel));
                }
                if right_w > 0 {
                    rects.push((dx + right_x, y, right_w, panel));
                }
                if left_w < 120 {
                    rects.push((dx, y, width, TOOLBAR_HEIGHT.min(panel)));
                }
            }
        } else {
            rects.push((dx, y, width, panel));
        }
    }
    if let Some(w) = wing
        && w.w > 0
        && w.h > 0
    {
        rects.push((w.x, w.y, w.w, w.h));
    }
    if let Some(t) = tuner
        && t.w > 0
        && t.h > 0
    {
        rects.push((t.x, t.y, t.w, t.h));
    }
    rects
}

fn parse_chord_mods(mods: &[String]) -> ChordModifiers {
    let mut out = ChordModifiers::EMPTY;
    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "shift" => out = out.union(ChordModifiers::SHIFT),
            "ctrl" | "control" => out = out.union(ChordModifiers::CTRL),
            "alt" => out = out.union(ChordModifiers::ALT),
            "super" | "meta" | "cmd" => out = out.union(ChordModifiers::SUPER),
            _ => {}
        }
    }
    out
}

fn to_hand_side(hand: HandAnchor) -> HandSide {
    match hand {
        HandAnchor::Left => HandSide::Left,
        HandAnchor::Right => HandSide::Right,
    }
}

struct FocusState {
    generation: u32,
    app_id: String,
    is_terminal: bool,
    is_secret: bool,
}

impl Default for FocusState {
    fn default() -> Self {
        Self {
            generation: 0,
            app_id: String::new(),
            is_terminal: false,
            is_secret: false,
        }
    }
}

struct WingUi {
    container: gtk::Box,
    title: gtk::Label,
    dir_btn: gtk::Button,
    flow: gtk::FlowBox,
}

struct TunerUi {
    container: gtk::Box,
    reset_btn: gtk::Button,
    proto_btns: [(PrototypePreset, gtk::Button); 4],
    snap_btns: [(QuickSnapPreset, gtk::Button); 5],
    smart_snap_btn: gtk::Button,
    grip_auto_btn: gtk::Button,
    dodge_auto_btn: gtk::Button,
    dir_btns: [(WingDirection, gtk::Button); 6],
    width_scale: gtk::Scale,
    width_val: gtk::Label,
    row_scale: gtk::Scale,
    row_val: gtk::Label,
    palm_scale: gtk::Scale,
    palm_val: gtk::Label,
    hz_scale: gtk::Scale,
    hz_val: gtk::Label,
    opacity_scale: gtk::Scale,
    opacity_val: gtk::Label,
    syncing: Cell<bool>,
}

struct Inner {
    app: gtk::Application,
    window: gtk::ApplicationWindow,
    canvas: gtk::Fixed,
    keyboard: Keyboard,
    wing_ui: WingUi,
    tuner_ui: TunerUi,
    compositor: CompositorKeyboard,
    sources: InputSources,
    clipboard: ClipboardHistory,
    rules: Cell<Rules>,
    tablet_cfg: RefCell<TabletUxConfig>,
    scale: Cell<f64>,
    wing_open: Cell<bool>,
    tuner_open: Cell<bool>,
    focus: RefCell<FocusState>,
    cursor_rect: Cell<Option<(i32, i32, i32, i32)>>,
    last_grip: Cell<GripSide>,
    stylus_active: Cell<bool>,
    text_input_active: Cell<bool>,
    compositor_quick_paste_eligible: Cell<bool>,
    quick_paste_generation: Cell<u32>,
    last_commands: Cell<Option<Commands>>,
    has_candidates: Cell<bool>,
    has_preedit: Cell<bool>,
    pending_quick_paste: Cell<Option<u64>>,
    dismissed_clipboard_id: Cell<Option<u64>>,
    /// Main keyboard anchored top-left `(x, y)` on stationary full-screen canvas.
    floating_pos: Cell<(i32, i32)>,
    drag_start_pos: Cell<(i32, i32)>,
    resize_start_scale: Cell<f64>,
    last_metrics: Cell<MonitorMetrics>,
    monitor_signals: RefCell<Option<(glib::WeakRef<gdk::Monitor>, Vec<glib::SignalHandlerId>)>>,
    monitors_list_signal: RefCell<Option<(glib::WeakRef<gtk::gio::ListModel>, glib::SignalHandlerId)>>,
    last_layout: Cell<Option<ZeroShiftLayout>>,
    pending_layout: Cell<bool>,
    save_dirty: Cell<bool>,
    save_timer: RefCell<Option<glib::SourceId>>,
    hide_timer: RefCell<Option<glib::SourceId>>,
    reader: RefCell<Option<glib::SourceId>>,
    listeners: RefCell<Vec<Box<dyn Fn(bool)>>>,
    on_edge_radial: RefCell<Option<Rc<dyn Fn(EdgeSide, i32)>>>,
    on_script_action: RefCell<Option<Rc<dyn Fn(String, u32)>>>,
}

#[derive(Clone)]
pub struct Osk(Rc<Inner>);

impl Osk {
    pub fn start(
        app: &gtk::Application,
        sources: &InputSources,
        clipboard: &ClipboardHistory,
    ) -> Option<Self> {
        let Some(compositor) =
            gdk::Display::default().and_then(|display| CompositorKeyboard::connect(&display))
        else {
            eprintln!(
                "bunt-shell: the compositor has no on-screen keyboard protocol for this shell"
            );
            return None;
        };
        let tablet_cfg = TabletUxConfig::load();
        let initial_scale = clamp_scale(tablet_cfg.keyboard.width_mm / DEFAULT_PROTO_B_WIDTH_MM);
        let initial_mode: OskMode = if compositor.supports_presentation() {
            tablet_cfg.keyboard.prototype.to_osk_mode()
        } else {
            OskMode::Docked
        };
        let keyboard = Keyboard::new(Rc::new(compositor.clone()), Room::Window);
        keyboard.enable_shell_controls();
        keyboard.set_mode(initial_mode);
        keyboard.set_scale(initial_scale);
        keyboard.set_preedit_supported(compositor.supports_presentation());
        keyboard.set_scroll_supported(compositor.supports_v4());

        let canvas = gtk::Fixed::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.put(keyboard.widget(), FLOATING_MARGIN_X as f64, FLOATING_MARGIN_TOP as f64);

        let wing_ui = build_wing_ui();
        canvas.put(&wing_ui.container, 0.0, 0.0);

        let tuner_ui = build_tuner_ui();
        canvas.put(&tuner_ui.container, 0.0, 0.0);

        let window = crate::layer_window(app, NAMESPACE);
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
            window.set_margin(edge, 0);
        }
        window.set_child(Some(&canvas));

        let osk = Self(Rc::new(Inner {
            app: app.clone(),
            window,
            canvas,
            keyboard,
            wing_ui,
            tuner_ui,
            compositor,
            sources: sources.clone(),
            clipboard: clipboard.clone(),
            rules: Cell::default(),
            tablet_cfg: RefCell::new(tablet_cfg),
            scale: Cell::new(initial_scale),
            wing_open: Cell::new(false),
            tuner_open: Cell::new(false),
            focus: RefCell::default(),
            cursor_rect: Cell::new(None),
            last_grip: Cell::new(GripSide::Unknown),
            stylus_active: Cell::new(false),
            text_input_active: Cell::new(false),
            compositor_quick_paste_eligible: Cell::new(false),
            quick_paste_generation: Cell::new(0),
            last_commands: Cell::new(None),
            has_candidates: Cell::new(false),
            has_preedit: Cell::new(false),
            pending_quick_paste: Cell::new(None),
            dismissed_clipboard_id: Cell::new(None),
            floating_pos: Cell::new((FLOATING_MARGIN_X, FLOATING_MARGIN_TOP)),
            drag_start_pos: Cell::new((FLOATING_MARGIN_X, FLOATING_MARGIN_TOP)),
            resize_start_scale: Cell::new(1.0),
            last_metrics: Cell::new(MonitorMetrics::tb375fc_2x()),
            monitor_signals: RefCell::default(),
            monitors_list_signal: RefCell::default(),
            last_layout: Cell::new(None),
            pending_layout: Cell::new(false),
            save_dirty: Cell::new(false),
            save_timer: RefCell::default(),
            hide_timer: RefCell::default(),
            reader: RefCell::default(),
            listeners: RefCell::default(),
            on_edge_radial: RefCell::default(),
            on_script_action: RefCell::default(),
        }));

        osk.follow_sources();
        let weak_clip = Rc::downgrade(&osk.0);
        osk.0.clipboard.subscribe(move || {
            if let Some(inner) = weak_clip.upgrade() {
                Osk(inner).sync_quick_paste();
            }
        });
        osk.connect_keyboard();
        osk.wire_wing_and_tuner();
        osk.sync_keyboard_from_config();
        osk.rebuild_wing_chips();
        osk.sync_tuner_controls();
        osk.clip_input();
        osk.apply_presentation();
        osk.0.compositor.watch_text_input();
        osk.read_every(READ_POINTER);

        let on_mode = osk.clone();
        mode::watch(move |mode| on_mode.mode_changed(mode));
        Some(osk)
    }

    pub fn window(&self) -> &gtk::ApplicationWindow {
        &self.0.window
    }

    pub fn is_up(&self) -> bool {
        self.0.rules.get().is_up()
    }

    pub fn toggle(&self) {
        self.read_text_input();
        self.decide(Rules::toggle_manual);
    }

    pub fn has_pending_save(&self) -> bool {
        self.0.save_dirty.get()
    }

    /// Hot-reload `TabletUxConfig` from disk (called by Phase 3 `gio::FileMonitor` with 0 polling).
    /// Preserves unsaved local `[keyboard]` Tuner edits when `save_dirty` is set so a self-generated
    /// monitor event (e.g. immediately after clicking Reset Defaults) never clobbers a follow-up slider drag.
    pub fn reload_tablet_config(&self, cfg: TabletUxConfig) {
        let mut next = cfg.sanitized();
        if self.0.save_dirty.get() {
            next.keyboard = self.0.tablet_cfg.borrow().keyboard.clone();
        }
        self.0.tablet_cfg.replace(next);
        self.sync_keyboard_from_config();
        self.rebuild_wing_chips();
        self.sync_tuner_controls();
        self.apply_presentation();
    }

    pub fn connect_edge_radial(&self, f: impl Fn(EdgeSide, i32) + 'static) {
        self.0.on_edge_radial.replace(Some(Rc::new(f)));
    }

    pub fn connect_script_action(&self, f: impl Fn(String, u32) + 'static) {
        self.0.on_script_action.replace(Some(Rc::new(f)));
    }

    /// Execute a declarative shortcut action (shared by satellite wing and radial workflow launcher).
    pub fn execute_action(&self, action: &ShortcutAction) {
        let inner = &self.0;
        // Fail-closed: never execute actions, app launches, scripts, or text injection while locked
        if inner.clipboard.action_locked() {
            return;
        }
        match action {
            ShortcutAction::Chord { mods, key } => {
                if inner.compositor.supports_v4() {
                    inner.compositor.press_chord(parse_chord_mods(mods), key);
                }
            }
            ShortcutAction::Text { text } => {
                let focus = inner.focus.borrow();
                if inner.compositor.supports_v4() && !focus.is_secret && focus.generation != 0 {
                    inner.compositor.commit_text(focus.generation, text);
                }
            }
            ShortcutAction::Key { key } => {
                let output = match key.as_str() {
                    "Escape" => Some(Output::Key(bunt_keyboard::layout::Special::Escape)),
                    "Tab" => Some(Output::Key(bunt_keyboard::layout::Special::Tab)),
                    "Return" => Some(Output::Return),
                    "BackSpace" => Some(Output::Delete),
                    "Up" => Some(Output::Key(bunt_keyboard::layout::Special::Up)),
                    "Down" => Some(Output::Key(bunt_keyboard::layout::Special::Down)),
                    "Left" => Some(Output::Key(bunt_keyboard::layout::Special::Left)),
                    "Right" => Some(Output::Key(bunt_keyboard::layout::Special::Right)),
                    other => {
                        let mut chars = other.chars();
                        match (chars.next(), chars.next()) {
                            (Some(c), None) => Some(Output::Char(c)),
                            _ => None,
                        }
                    }
                };
                if let Some(output) = output {
                    inner.compositor.send(output);
                }
            }
            ShortcutAction::Window { action } => {
                if inner.compositor.supports_v4() {
                    let act = match action.as_str() {
                        "tile_left" => Some(WindowAction::TileLeft),
                        "tile_right" => Some(WindowAction::TileRight),
                        "maximize" => Some(WindowAction::Maximize),
                        "restore" => Some(WindowAction::Restore),
                        _ => None,
                    };
                    if let Some(act) = act {
                        inner.compositor.window_action(act);
                    }
                }
            }
            ShortcutAction::ToggleOsk => self.toggle(),
            ShortcutAction::Screenshot => {
                inner.app.activate_action("screenshot", None);
            }
            ShortcutAction::Launch { desktop_id } => {
                if let Some(info) = gio_unix::DesktopAppInfo::new(desktop_id) {
                    let ctx = gdk::Display::default().map(|d| crate::app_launch_context(&d));
                    let _ = info.launch(&[], ctx.as_ref());
                }
            }
            ShortcutAction::Script { name, timeout_sec } => {
                let cb = inner.on_script_action.borrow().clone();
                if let Some(cb) = cb {
                    cb(
                        name.clone(),
                        timeout_sec.unwrap_or(DEFAULT_SCRIPT_TIMEOUT_SEC),
                    );
                }
            }
        }
    }

    pub fn subscribe(&self, listener: impl Fn(bool) + 'static) {
        listener(self.is_up());
        self.0.listeners.borrow_mut().push(Box::new(listener));
    }

    fn notify_visibility(&self, shown: bool) {
        for listener in self.0.listeners.borrow().iter() {
            listener(shown);
        }
    }

    pub fn menubar_button(&self, tr: &Rc<Translations>) -> gtk::Button {
        let show_label = tr.get("osk-toggle-show");
        let button = gtk::Button::builder()
            .icon_name("input-keyboard-symbolic")
            .tooltip_text(&show_label)
            .css_classes(["osk-toggle"])
            .build();
        button.update_property(&[gtk::accessible::Property::Label(&show_label)]);
        let toggled = self.clone();
        button.connect_clicked(move |_| toggled.toggle());
        let weak = button.downgrade();
        let tr = tr.clone();
        self.subscribe(move |up| {
            let Some(button) = weak.upgrade() else {
                return;
            };
            let label = tr.get(if up {
                "osk-toggle-hide"
            } else {
                "osk-toggle-show"
            });
            if up {
                button.add_css_class("active");
            } else {
                button.remove_css_class("active");
            }
            button.set_tooltip_text(Some(&label));
            button.update_property(&[gtk::accessible::Property::Label(&label)]);
        });
        button
    }

    fn follow_sources(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.sources.subscribe(move |sources| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let several = sources.sources().len() > 1;
            match sources.current() {
                Some(current) => {
                    inner
                        .keyboard
                        .set_input_source(&current.id, Some(&current.name), several)
                }
                None => inner.keyboard.set_globe(several),
            }
        });
    }

    fn sync_keyboard_from_config(&self) {
        let inner = &self.0;
        let metrics = MonitorMetrics::from_window(&inner.window)
            .unwrap_or_else(MonitorMetrics::tb375fc_2x);
        let cfg = inner.tablet_cfg.borrow();
        let kb_cfg = &cfg.keyboard;
        let mode = self.effective_mode();
        let scale = clamp_scale(kb_cfg.width_mm / DEFAULT_PROTO_B_WIDTH_MM);
        inner.scale.set(scale);
        inner.keyboard.set_scale(scale);
        inner.keyboard.set_mode(mode);
        inner.keyboard.set_mode_label(kb_cfg.prototype.toolbar_label());
        inner.keyboard.set_hand_side(to_hand_side(kb_cfg.hand));
        inner.keyboard.set_palm_guard_px(kb_cfg.palm_guard_px_for(metrics));
        inner
            .keyboard
            .set_joystick_max_hz(kb_cfg.joystick_max_hz as f32);
        inner.keyboard.set_panel_opacity(kb_cfg.opacity);
        let row_override = match mode {
            OskMode::Floating => Some(kb_cfg.row_height_px_for(metrics)),
            OskMode::Split | OskMode::Docked => None,
        };
        inner.keyboard.set_row_height_override(row_override);
        inner
            .wing_ui
            .dir_btn
            .set_label(kb_cfg.wing_direction.short_label());
    }

    fn connect_keyboard(&self) {
        let sources = self.0.sources.clone();
        self.0.keyboard.connect_next_source(move || {
            if let Some(next) = next_source(&sources) {
                sources.select(&next);
            }
        });
        let compositor = self.0.compositor.clone();
        self.0
            .keyboard
            .connect_candidate(move |serial, index| compositor.select_candidate(serial, index));
        let compositor_scroll = self.0.compositor.clone();
        self.0.keyboard.connect_scroll_axis(move |dx, dy| {
            compositor_scroll.scroll_axis(dx, dy);
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_return(move || {
            if let Some(inner) = weak.upgrade() {
                let mut rules = inner.rules.get();
                rules.submitted();
                inner.rules.set(rules);
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_hide(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).decide(Rules::hide_key);
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_wing_toggle(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).toggle_wing();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_tuner_toggle(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).toggle_tuner();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_hand_swap(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).swap_hand();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_mode_cycle(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).cycle_prototype();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_size_cycle(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).cycle_size();
            }
        });
        let weak_begin = Rc::downgrade(&self.0);
        let weak_move = Rc::downgrade(&self.0);
        let weak_end = Rc::downgrade(&self.0);
        self.0.keyboard.connect_drag(
            move || {
                if let Some(inner) = weak_begin.upgrade() {
                    inner.drag_start_pos.set(inner.floating_pos.get());
                }
            },
            move |dx, dy| {
                if let Some(inner) = weak_move.upgrade() {
                    Osk(inner).drag_by(dx, dy);
                }
            },
            move || {
                if let Some(inner) = weak_end.upgrade() {
                    Osk(inner).finish_drag();
                }
            },
        );
        let weak_resize_begin = Rc::downgrade(&self.0);
        let weak_resize = Rc::downgrade(&self.0);
        let weak_resize_end = Rc::downgrade(&self.0);
        self.0.keyboard.connect_resize(
            move || {
                if let Some(inner) = weak_resize_begin.upgrade() {
                    inner.resize_start_scale.set(inner.scale.get());
                }
            },
            move |dx, dy| {
                if let Some(inner) = weak_resize.upgrade() {
                    Osk(inner).resize_by(dx, dy);
                }
            },
            move || {
                if let Some(inner) = weak_resize_end.upgrade() {
                    inner.tablet_cfg.borrow().save_keyboard_section();
                }
            },
        );
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_quick_paste(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).trigger_quick_paste();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_expand_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).apply_input_region();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_concealed(move || {
            if let Some(inner) = weak.upgrade()
                && !inner.keyboard.is_revealed()
            {
                inner.wing_ui.container.set_visible(false);
                inner.tuner_ui.container.set_visible(false);
                inner.window.set_visible(false);
            }
        });
    }

    fn wire_wing_and_tuner(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.wing_ui.dir_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let osk = Osk(inner);
                {
                    let mut cfg = osk.0.tablet_cfg.borrow_mut();
                    cfg.keyboard.wing_direction = match cfg.keyboard.wing_direction {
                        WingDirection::Auto => WingDirection::Inner,
                        WingDirection::Inner => WingDirection::Top,
                        WingDirection::Top => WingDirection::Bottom,
                        WingDirection::Bottom => WingDirection::Left,
                        WingDirection::Left => WingDirection::Right,
                        WingDirection::Right => WingDirection::Auto,
                    };
                    cfg.save_keyboard_section();
                }
                osk.sync_keyboard_from_config();
                osk.sync_tuner_controls();
                osk.reposition_satellites_only();
            }
        });

        // Prototype buttons in live tuner
        for (preset, btn) in &self.0.tuner_ui.proto_btns {
            let preset = *preset;
            let weak = Rc::downgrade(&self.0);
            btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let osk = Osk(inner);
                    {
                        let mut cfg = osk.0.tablet_cfg.borrow_mut();
                        cfg.keyboard.prototype = preset;
                        cfg.save_keyboard_section();
                    }
                    osk.sync_keyboard_from_config();
                    osk.sync_tuner_controls();
                    osk.apply_presentation();
                }
            });
        }

        // Quick 5-zone snap buttons + smart grip snap in live tuner
        for (preset, btn) in &self.0.tuner_ui.snap_btns {
            let preset = *preset;
            let weak = Rc::downgrade(&self.0);
            btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    Osk(inner).snap_to_preset(preset);
                }
            });
        }
        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.smart_snap_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).snap_to_detected_grip();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.grip_auto_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let osk = Osk(inner);
                {
                    let mut cfg = osk.0.tablet_cfg.borrow_mut();
                    cfg.keyboard.grip_auto_side = !cfg.keyboard.grip_auto_side;
                    cfg.save_keyboard_section();
                }
                osk.sync_tuner_controls();
            }
        });
        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.dodge_auto_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let osk = Osk(inner);
                {
                    let mut cfg = osk.0.tablet_cfg.borrow_mut();
                    cfg.keyboard.cursor_auto_dodge = !cfg.keyboard.cursor_auto_dodge;
                    cfg.save_keyboard_section();
                }
                osk.sync_tuner_controls();
                osk.apply_presentation();
            }
        });

        // Wing direction buttons in live tuner (ZERO shift on main keyboard!)
        for (dir, btn) in &self.0.tuner_ui.dir_btns {
            let dir = *dir;
            let weak = Rc::downgrade(&self.0);
            btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let osk = Osk(inner);
                    {
                        let mut cfg = osk.0.tablet_cfg.borrow_mut();
                        cfg.keyboard.wing_direction = dir;
                        cfg.save_keyboard_section();
                    }
                    osk.sync_keyboard_from_config();
                    osk.sync_tuner_controls();
                    osk.reposition_satellites_only();
                }
            });
        }

        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.width_scale.connect_value_changed(move |s| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.tuner_ui.syncing.get() {
                return;
            }
            let val = s.value().round().clamp(MIN_WIDTH_MM, MAX_WIDTH_MM);
            inner.tuner_ui.width_val.set_label(&format!("{val:.0} mm"));
            inner.tablet_cfg.borrow_mut().keyboard.width_mm = val;
            let scale = clamp_scale(val / DEFAULT_PROTO_B_WIDTH_MM);
            inner.scale.set(scale);
            inner.keyboard.set_scale(scale);
            let osk = Osk(inner);
            osk.apply_presentation();
            osk.schedule_save();
        });

        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.row_scale.connect_value_changed(move |s| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.tuner_ui.syncing.get() {
                return;
            }
            let val = (s.value().round() as i32).clamp(MIN_ROW_HEIGHT_PX, MAX_ROW_HEIGHT_PX);
            inner.tuner_ui.row_val.set_label(&format!("{val} px"));
            inner.tablet_cfg.borrow_mut().keyboard.row_height_px = val;
            let osk = Osk(inner);
            osk.sync_keyboard_from_config();
            osk.apply_presentation();
            osk.schedule_save();
        });

        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.palm_scale.connect_value_changed(move |s| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.tuner_ui.syncing.get() {
                return;
            }
            let val = s.value().round().clamp(MIN_PALM_GUARD_MM, MAX_PALM_GUARD_MM);
            inner.tuner_ui.palm_val.set_label(&format!("{val:.0} mm"));
            inner.tablet_cfg.borrow_mut().keyboard.palm_guard_mm = val;
            let osk = Osk(inner);
            osk.sync_keyboard_from_config();
            osk.reposition_satellites_only();
            osk.schedule_save();
        });

        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.hz_scale.connect_value_changed(move |s| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.tuner_ui.syncing.get() {
                return;
            }
            let val = s.value().round().clamp(MIN_JOYSTICK_HZ, MAX_JOYSTICK_HZ);
            inner.tuner_ui.hz_val.set_label(&format!("{val:.0} Hz"));
            inner.tablet_cfg.borrow_mut().keyboard.joystick_max_hz = val;
            let osk = Osk(inner);
            osk.sync_keyboard_from_config();
            osk.schedule_save();
        });

        let weak = Rc::downgrade(&self.0);
        self.0
            .tuner_ui
            .opacity_scale
            .connect_value_changed(move |s| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.tuner_ui.syncing.get() {
                    return;
                }
                let pct = s.value().round();
                let op = (pct / 100.0).clamp(MIN_OPACITY, MAX_OPACITY);
                inner
                    .tuner_ui
                    .opacity_val
                    .set_label(&format!("{:.0}%", op * 100.0));
                inner.tablet_cfg.borrow_mut().keyboard.opacity = op;
                let osk = Osk(inner);
                osk.sync_keyboard_from_config();
                osk.schedule_save();
            });

        let weak = Rc::downgrade(&self.0);
        self.0.tuner_ui.reset_btn.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let mut candidate = inner.tablet_cfg.borrow().clone();
            candidate.keyboard = crate::tablet_ux_config::KeyboardUxConfig::default();
            let Some(path) = crate::tablet_ux_config::tablet_ux_config_path() else {
                eprintln!(
                    "bunt-shell: failed to persist keyboard reset: config path unavailable"
                );
                return;
            };
            if let Err(err) = candidate.save_keyboard_section_to(&path) {
                eprintln!(
                    "bunt-shell: failed to persist keyboard reset to {}: {err}",
                    path.display()
                );
                return;
            }
            cancel(&inner.save_timer);
            inner.save_dirty.set(false);
            let next_scale = clamp_scale(candidate.keyboard.width_mm / DEFAULT_PROTO_B_WIDTH_MM);
            inner.tablet_cfg.replace(candidate);
            inner.scale.set(next_scale);
            inner.keyboard.set_scale(next_scale);
            let osk = Osk(inner);
            osk.sync_keyboard_from_config();
            osk.sync_tuner_controls();
            osk.apply_presentation();
        });
    }

    fn sync_tuner_controls(&self) {
        let inner = &self.0;
        let cfg = inner.tablet_cfg.borrow();
        let kb = &cfg.keyboard;
        inner.tuner_ui.syncing.set(true);
        for (preset, btn) in &inner.tuner_ui.proto_btns {
            if *preset == kb.prototype {
                btn.add_css_class("active");
            } else {
                btn.remove_css_class("active");
            }
        }
        let (ax, ay) = if self.is_landscape() {
            (kb.landscape_anchor_x, kb.landscape_anchor_y)
        } else {
            (kb.portrait_anchor_x, kb.portrait_anchor_y)
        };
        let is_floating = matches!(kb.prototype, PrototypePreset::ProtoB | PrototypePreset::ProtoA);
        for (snap, btn) in &inner.tuner_ui.snap_btns {
            if is_floating && snap.matches(ax, ay) {
                btn.add_css_class("active");
            } else {
                btn.remove_css_class("active");
            }
        }
        let grip_tag = match inner.last_grip.get() {
            GripSide::Left => "🤚左握",
            GripSide::Right => "🤚右握",
            GripSide::Both => "🙌双握",
            GripSide::Unknown => "🤚归位",
        };
        inner.tuner_ui.smart_snap_btn.set_label(grip_tag);
        if kb.grip_auto_side {
            inner.tuner_ui.grip_auto_btn.add_css_class("active");
        } else {
            inner.tuner_ui.grip_auto_btn.remove_css_class("active");
        }
        if kb.cursor_auto_dodge {
            inner.tuner_ui.dodge_auto_btn.add_css_class("active");
        } else {
            inner.tuner_ui.dodge_auto_btn.remove_css_class("active");
        }
        for (dir, btn) in &inner.tuner_ui.dir_btns {
            if *dir == kb.wing_direction {
                btn.add_css_class("active");
            } else {
                btn.remove_css_class("active");
            }
        }
        inner.tuner_ui.width_scale.set_value(kb.width_mm);
        inner
            .tuner_ui
            .width_val
            .set_label(&format!("{:.0} mm", kb.width_mm));
        inner.tuner_ui.row_scale.set_value(f64::from(kb.row_height_px));
        inner
            .tuner_ui
            .row_val
            .set_label(&format!("{} px", kb.row_height_px));
        inner.tuner_ui.palm_scale.set_value(kb.palm_guard_mm);
        inner
            .tuner_ui
            .palm_val
            .set_label(&format!("{:.0} mm", kb.palm_guard_mm));
        inner.tuner_ui.hz_scale.set_value(kb.joystick_max_hz);
        inner
            .tuner_ui
            .hz_val
            .set_label(&format!("{:.0} Hz", kb.joystick_max_hz));
        inner.tuner_ui.opacity_scale.set_value(kb.opacity * 100.0);
        inner
            .tuner_ui
            .opacity_val
            .set_label(&format!("{:.0}%", kb.opacity * 100.0));
        inner.tuner_ui.syncing.set(false);
    }

    fn rebuild_wing_chips(&self) {
        let inner = &self.0;
        let flow = &inner.wing_ui.flow;
        while let Some(child) = flow.first_child() {
            flow.remove(&child);
        }
        let (profile_name, items): (String, Vec<ShortcutItem>) = {
            let focus = inner.focus.borrow();
            let cfg = inner.tablet_cfg.borrow();
            let (name, profile) = cfg.match_profile(&focus.app_id, focus.is_terminal);
            (name.to_string(), profile.shortcuts.clone())
        };
        let focus_app = inner.focus.borrow().app_id.clone();
        let title_text = if focus_app.is_empty() {
            format!("⚡ {profile_name}")
        } else {
            format!("⚡ {profile_name} · {focus_app}")
        };
        inner.wing_ui.title.set_label(&title_text);

        for item in items {
            let text = match &item.hint {
                Some(h) if !h.is_empty() => format!("{} {}", item.label, h),
                _ => item.label.clone(),
            };
            let btn = gtk::Button::builder()
                .label(&text)
                .css_classes(["osk-wing-chip"])
                .focusable(false)
                .build();
            let action = item.action.clone();
            let weak = Rc::downgrade(&self.0);
            btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    Osk(inner).execute_action(&action);
                }
            });
            flow.insert(&btn, -1);
        }
    }

    fn toggle_wing(&self) {
        let next = !self.0.wing_open.get();
        self.0.wing_open.set(next);
        self.0.keyboard.set_wing_active(next);
        if next {
            self.rebuild_wing_chips();
        }
        // ZERO-SHIFT: only position satellite wing & update input region; main keyboard stays fixed!
        self.reposition_satellites_only();
    }

    fn toggle_tuner(&self) {
        let next = !self.0.tuner_open.get();
        self.0.tuner_open.set(next);
        self.0.keyboard.set_tuner_active(next);
        if next {
            self.sync_tuner_controls();
        } else {
            self.flush_save();
        }
        // ZERO-SHIFT: only position tuner drawer & update input region; main keyboard stays fixed!
        self.reposition_satellites_only();
    }

    fn schedule_save(&self) {
        self.0.save_dirty.set(true);
        cancel(&self.0.save_timer);
        let weak = Rc::downgrade(&self.0);
        let timer = glib::timeout_add_local_once(Duration::from_millis(320), move || {
            if let Some(inner) = weak.upgrade() {
                inner.save_timer.borrow_mut().take();
                if inner.save_dirty.replace(false) {
                    inner.tablet_cfg.borrow().save_keyboard_section();
                }
            }
        });
        self.0.save_timer.replace(Some(timer));
    }

    fn flush_save(&self) {
        cancel(&self.0.save_timer);
        if self.0.save_dirty.replace(false) {
            self.0.tablet_cfg.borrow().save_keyboard_section();
        }
    }

    fn swap_hand(&self) {
        {
            let mut cfg = self.0.tablet_cfg.borrow_mut();
            cfg.keyboard.hand = cfg.keyboard.hand.toggled();
            let is_landscape = self.is_landscape();
            let target_x = match cfg.keyboard.hand {
                HandAnchor::Left => 0.02,
                HandAnchor::Right => 0.98,
            };
            if is_landscape {
                cfg.keyboard.landscape_anchor_x = target_x;
            } else {
                cfg.keyboard.portrait_anchor_x = target_x;
            }
            cfg.save_keyboard_section();
        }
        self.sync_keyboard_from_config();
        self.sync_tuner_controls();
        self.apply_presentation();
    }

    pub(crate) fn snap_to_preset(&self, preset: QuickSnapPreset) {
        let is_landscape = self.is_landscape();
        {
            let mut cfg = self.0.tablet_cfg.borrow_mut();
            if matches!(
                cfg.keyboard.prototype,
                PrototypePreset::Docked | PrototypePreset::ProtoC
            ) {
                cfg.keyboard.prototype = PrototypePreset::ProtoB;
            }
            let (xr, yr, hand_opt) = preset.target();
            if let Some(hand) = hand_opt {
                cfg.keyboard.hand = hand;
            }
            if is_landscape {
                cfg.keyboard.landscape_anchor_x = xr;
                cfg.keyboard.landscape_anchor_y = yr;
            } else {
                cfg.keyboard.portrait_anchor_x = xr;
                cfg.keyboard.portrait_anchor_y = yr;
            }
            cfg.save_keyboard_section();
        }
        self.sync_keyboard_from_config();
        self.sync_tuner_controls();
        self.apply_presentation();
    }

    pub(crate) fn snap_to_detected_grip(&self) {
        let metrics = MonitorMetrics::from_window(&self.0.window)
            .unwrap_or_else(MonitorMetrics::tb375fc_2x);
        let is_landscape = metrics.logical_w >= metrics.logical_h;
        let (hand, yr) = {
            let cfg = self.0.tablet_cfg.borrow();
            let yr = if is_landscape {
                cfg.keyboard.landscape_anchor_y
            } else {
                cfg.keyboard.portrait_anchor_y
            };
            (cfg.keyboard.hand, yr)
        };
        let preset = resolve_smart_grip_snap(
            self.0.last_grip.get(),
            hand,
            yr,
            self.0.cursor_rect.get(),
            metrics.logical_h,
        );
        self.snap_to_preset(preset);
    }

    fn effective_mode(&self) -> OskMode {
        if !self.0.compositor.supports_presentation() {
            return OskMode::Docked;
        }
        let cfg = self.0.tablet_cfg.borrow();
        let focus = self.0.focus.borrow();
        let (_, profile) = cfg.match_profile(&focus.app_id, focus.is_terminal);
        profile
            .preferred_mode
            .unwrap_or(cfg.keyboard.prototype)
            .to_osk_mode()
    }

    fn is_landscape(&self) -> bool {
        let metrics = MonitorMetrics::from_window(&self.0.window).unwrap_or_else(MonitorMetrics::tb375fc_2x);
        metrics.logical_w >= metrics.logical_h
    }

    fn cycle_prototype(&self) {
        if !self.0.compositor.supports_presentation() {
            return;
        }
        {
            let mut cfg = self.0.tablet_cfg.borrow_mut();
            cfg.keyboard.prototype = cfg.keyboard.prototype.next();
            cfg.save_keyboard_section();
        }
        self.sync_keyboard_from_config();
        self.sync_tuner_controls();
        self.apply_presentation();
    }

    fn cycle_size(&self) {
        let next = next_scale_preset(self.0.scale.get());
        self.0.scale.set(next);
        self.0.keyboard.set_scale(next);
        {
            let mut cfg = self.0.tablet_cfg.borrow_mut();
            cfg.keyboard.width_mm = (72.0 * next).clamp(MIN_WIDTH_MM, MAX_WIDTH_MM);
            cfg.save_keyboard_section();
        }
        self.sync_tuner_controls();
        self.apply_presentation();
    }

    fn drag_by(&self, dx: f64, dy: f64) {
        let inner = &self.0;
        if self.effective_mode() != OskMode::Floating || !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let Some(metrics) = MonitorMetrics::from_window(&inner.window) else {
            return;
        };
        let (screen_w, screen_h) = (metrics.logical_w, metrics.logical_h);
        let (room, panel) = inner.keyboard.heights();
        let win_w = inner.tablet_cfg.borrow().keyboard.pod_width_px_for(metrics);
        let win_h = room + panel;
        let max_left = (screen_w - win_w - FLOATING_MARGIN_X).max(FLOATING_MARGIN_X);
        let max_top = (screen_h - win_h - FLOATING_MARGIN_BOTTOM).max(FLOATING_MARGIN_TOP);
        let (left, top) = apply_floating_drag(inner.drag_start_pos.get(), dx, dy, max_left, max_top);
        if (left, top) != inner.floating_pos.get() {
            inner.floating_pos.set((left, top));
            inner
                .canvas
                .move_(inner.keyboard.widget(), f64::from(left), f64::from(top));
            self.reposition_satellites_only();
        }
    }

    fn finish_drag(&self) {
        let inner = &self.0;
        if self.effective_mode() != OskMode::Floating {
            return;
        }
        if let Some(metrics) = MonitorMetrics::from_window(&inner.window) {
            let (screen_w, screen_h) = (metrics.logical_w, metrics.logical_h);
            let (room, panel) = inner.keyboard.heights();
            let win_w = inner.tablet_cfg.borrow().keyboard.pod_width_px_for(metrics);
            let win_h = room + panel;
            let (left, top) = inner.floating_pos.get();
            let (xr, yr) = origin_to_ratios(screen_w, screen_h, win_w, win_h, left, top);
            let mut cfg = inner.tablet_cfg.borrow_mut();
            if screen_w >= screen_h {
                cfg.keyboard.landscape_anchor_x = xr;
                cfg.keyboard.landscape_anchor_y = yr;
            } else {
                cfg.keyboard.portrait_anchor_x = xr;
                cfg.keyboard.portrait_anchor_y = yr;
            }
            cfg.save_keyboard_section();
        }
    }

    fn resize_by(&self, offset_x: f64, offset_y: f64) {
        let inner = &self.0;
        if self.effective_mode() != OskMode::Floating {
            return;
        }
        let Some(metrics) = MonitorMetrics::from_window(&inner.window) else {
            return;
        };
        let screen_w = metrics.logical_w;
        let next_scale =
            compute_resized_scale(inner.resize_start_scale.get(), screen_w, offset_x, offset_y);
        if (next_scale - inner.scale.get()).abs() < 0.01 {
            return;
        }
        inner.scale.set(next_scale);
        inner.keyboard.set_scale(next_scale);
        {
            let mut cfg = inner.tablet_cfg.borrow_mut();
            cfg.keyboard.width_mm = (72.0 * next_scale).clamp(MIN_WIDTH_MM, MAX_WIDTH_MM);
        }
        self.sync_tuner_controls();
        self.apply_presentation();
    }

    fn schedule_presentation(&self) {
        if self.0.pending_layout.replace(true) {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.pending_layout.set(false);
                Osk(inner).apply_presentation();
            }
        });
    }

    /// Reposition ONLY the satellite shortcut wing and live tuner drawer around the stationary
    /// main keyboard rect (strict 0px main-keyboard shift guarantee).
    fn reposition_satellites_only(&self) {
        let inner = &self.0;
        let metrics = MonitorMetrics::from_window(&inner.window)
            .unwrap_or_else(MonitorMetrics::tb375fc_2x);
        let (screen_w, screen_h) = (metrics.logical_w, metrics.logical_h);
        let (room, panel) = inner.keyboard.heights();
        let mode = self.effective_mode();
        let kb_w = match mode {
            OskMode::Floating => inner.tablet_cfg.borrow().keyboard.pod_width_px_for(metrics),
            OskMode::Docked | OskMode::Split => screen_w,
        };
        let (left, top) = inner.floating_pos.get();
        let kb_panel_rect = Rect {
            x: left,
            y: top + room,
            w: kb_w,
            h: panel,
        };
        let anchor_rect = satellite_anchor_rect(kb_panel_rect, mode, inner.has_candidates.get());
        let (wing_dir, hand) = {
            let cfg = inner.tablet_cfg.borrow();
            let focus = inner.focus.borrow();
            let (_, profile) = cfg.match_profile(&focus.app_id, focus.is_terminal);
            let dir = if cfg.keyboard.wing_direction == WingDirection::Auto {
                profile
                    .preferred_wing_direction
                    .unwrap_or(WingDirection::Auto)
            } else {
                cfg.keyboard.wing_direction
            };
            (dir, cfg.keyboard.hand)
        };
        let revealed = inner.keyboard.is_revealed();
        let layout = compute_zero_shift_layout(
            (screen_w, screen_h),
            anchor_rect,
            revealed && inner.wing_open.get(),
            wing_dir,
            revealed && inner.tuner_open.get(),
            hand,
        );
        if let Some(wr) = layout.wing {
            inner.wing_ui.container.set_size_request(wr.w, wr.h);
            inner
                .canvas
                .move_(&inner.wing_ui.container, f64::from(wr.x), f64::from(wr.y));
            inner.wing_ui.container.set_visible(true);
        } else {
            inner.wing_ui.container.set_visible(false);
        }
        if let Some(tr) = layout.tuner {
            inner.tuner_ui.container.set_size_request(tr.w, tr.h);
            inner
                .canvas
                .move_(&inner.tuner_ui.container, f64::from(tr.x), f64::from(tr.y));
            inner.tuner_ui.container.set_visible(true);
        } else {
            inner.tuner_ui.container.set_visible(false);
        }
        inner.last_layout.set(Some(layout));
        self.apply_input_region();
    }

    fn apply_presentation(&self) {
        let inner = &self.0;
        let mode = self.effective_mode();
        if inner.keyboard.mode() != mode {
            inner.keyboard.set_mode(mode);
        }
        let metrics = MonitorMetrics::from_window(&inner.window)
            .unwrap_or_else(MonitorMetrics::tb375fc_2x);
        let (screen_w, screen_h) = (metrics.logical_w, metrics.logical_h);
        if metrics != inner.last_metrics.get() {
            inner.last_metrics.set(metrics);
            let kb_cfg = &inner.tablet_cfg.borrow().keyboard;
            inner.keyboard.set_palm_guard_px(kb_cfg.palm_guard_px_for(metrics));
            let row_override = match mode {
                OskMode::Floating => Some(kb_cfg.row_height_px_for(metrics)),
                OskMode::Split | OskMode::Docked => None,
            };
            inner.keyboard.set_row_height_override(row_override);
        }
        inner.keyboard.set_screen_height(screen_h);
        let (room, panel) = inner.keyboard.heights();
        let total_h = room + panel;

        let (win_w, left, top) = match mode {
            OskMode::Floating => {
                let (win_w, xr, yr, auto_dodge) = {
                    let cfg = inner.tablet_cfg.borrow();
                    let (xr, yr) = if screen_w >= screen_h {
                        (cfg.keyboard.landscape_anchor_x, cfg.keyboard.landscape_anchor_y)
                    } else {
                        (cfg.keyboard.portrait_anchor_x, cfg.keyboard.portrait_anchor_y)
                    };
                    (
                        cfg.keyboard.pod_width_px_for(metrics),
                        xr,
                        yr,
                        cfg.keyboard.cursor_auto_dodge,
                    )
                };
                let (left, mut top) =
                    floating_origin(screen_w, screen_h, win_w, total_h, xr, yr);
                if auto_dodge && let Some(cursor) = inner.cursor_rect.get() {
                    let kb_rect = Rect {
                        x: left,
                        y: top,
                        w: win_w,
                        h: total_h,
                    };
                    top = cursor_dodge_top(screen_h, kb_rect, cursor);
                }
                (win_w, left, top)
            }
            OskMode::Docked | OskMode::Split => {
                let top = (screen_h - total_h).max(0);
                (screen_w, 0, top)
            }
        };

        inner.floating_pos.set((left, top));
        inner.keyboard.set_target_width(win_w);
        let kb = inner.keyboard.widget();
        kb.set_size_request(win_w, total_h);
        inner.canvas.move_(kb, f64::from(left), f64::from(top));

        inner
            .compositor
            .set_presentation(mode, mode == OskMode::Docked);
        inner.keyboard.reflow_candidates();
        self.reposition_satellites_only();
        if inner.keyboard.is_revealed() {
            let (fill, centered) = insets_for(mode, panel);
            set_insets(fill, centered);
        }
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
                Osk(inner).schedule_presentation();
            }
        });
        let weak_w = Rc::downgrade(&self.0);
        let id_w = monitor.connect_width_mm_notify(move |_| {
            if let Some(inner) = weak_w.upgrade() {
                Osk(inner).schedule_presentation();
            }
        });
        let weak_h = Rc::downgrade(&self.0);
        let id_h = monitor.connect_height_mm_notify(move |_| {
            if let Some(inner) = weak_h.upgrade() {
                Osk(inner).schedule_presentation();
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

    fn clip_input(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.window.connect_realize(move |window| {
            let Some(surface) = window.surface() else {
                return;
            };
            let display = WidgetExt::display(window);
            if let Some(inner) = weak.upgrade() {
                let osk = Osk(inner);
                osk.reconcile_active_monitor();
                osk.clear_monitors_list_signal();
                let monitors = display.monitors();
                let weak_hotplug = weak.clone();
                let id_hotplug = monitors.connect_items_changed(move |_, _, _, _| {
                    if let Some(inner) = weak_hotplug.upgrade() {
                        let osk = Osk(inner);
                        osk.reconcile_active_monitor();
                        osk.schedule_presentation();
                    }
                });
                osk.0
                    .monitors_list_signal
                    .replace(Some((monitors.downgrade(), id_hotplug)));
            }
            let weak_scale = weak.clone();
            surface.connect_scale_notify(move |_| {
                if let Some(inner) = weak_scale.upgrade() {
                    Osk(inner).schedule_presentation();
                }
            });
            let weak_enter = weak.clone();
            surface.connect_enter_monitor(move |_, monitor| {
                if let Some(inner) = weak_enter.upgrade() {
                    let osk = Osk(inner);
                    osk.track_monitor_geometry(monitor);
                    osk.schedule_presentation();
                }
            });
            let weak_leave = weak.clone();
            surface.connect_leave_monitor(move |_, _| {
                if let Some(inner) = weak_leave.upgrade() {
                    let osk = Osk(inner);
                    osk.reconcile_active_monitor();
                    osk.schedule_presentation();
                }
            });
            let weak = weak.clone();
            surface.connect_layout(move |_, _, _| {
                if let Some(inner) = weak.upgrade() {
                    let osk = Osk(inner);
                    if let Some(metrics) = MonitorMetrics::from_window(&osk.0.window)
                        && metrics != osk.0.last_metrics.get()
                    {
                        osk.schedule_presentation();
                    } else {
                        osk.0.keyboard.reflow_candidates();
                        osk.apply_input_region();
                    }
                }
            });
        });
        let weak_unr = Rc::downgrade(&self.0);
        self.0.window.connect_unrealize(move |_| {
            if let Some(inner) = weak_unr.upgrade() {
                let osk = Osk(inner);
                osk.clear_monitor_signals();
                osk.clear_monitors_list_signal();
            }
        });
    }

    fn apply_input_region(&self) {
        let inner = &self.0;
        let Some(surface) = inner.window.surface() else {
            return;
        };
        let region = gtk::cairo::Region::create();
        if inner.keyboard.is_revealed() {
            let (room, panel) = inner.keyboard.heights();
            let (dx, dy) = inner.window.surface_transform();
            let mode = self.effective_mode();
            let (left, top) = inner.floating_pos.get();
            let metrics = MonitorMetrics::from_window(&inner.window)
                .unwrap_or_else(MonitorMetrics::tb375fc_2x);
            let screen_w = metrics.logical_w;
            let target_w = match mode {
                OskMode::Floating => inner.tablet_cfg.borrow().keyboard.pod_width_px_for(metrics),
                OskMode::Docked | OskMode::Split => screen_w,
            };
            let effective_w = target_w.max(inner.keyboard.widget().width());
            let effective_panel = panel.max((inner.keyboard.widget().height() - room).max(0));
            let layout = inner.last_layout.get();
            let wing = layout.and_then(|l| l.wing).map(|r| Rect {
                x: r.x + dx.floor() as i32,
                y: r.y + dy.floor() as i32,
                w: r.w,
                h: r.h,
            });
            let tuner = layout.and_then(|l| l.tuner).map(|r| Rect {
                x: r.x + dx.floor() as i32,
                y: r.y + dy.floor() as i32,
                w: r.w,
                h: r.h,
            });
            for (x, y, w, h) in input_rects(
                mode,
                dx.floor() as i32 + left,
                dy.floor() as i32 + top,
                room,
                effective_w,
                effective_panel,
                inner.keyboard.split_gap_ratios(),
                inner.keyboard.is_candidates_expanded(),
                inner.keyboard.candidate_sheet_top(),
                inner.has_candidates.get(),
                wing,
                tuner,
            ) {
                let _ = region.union_rectangle(&gtk::cairo::RectangleInt::new(x, y, w, h));
            }
        }
        surface.set_input_region(Some(&region));
    }

    fn mode_changed(&self, mode: InputMode) {
        self.read_text_input();
        self.decide(|rules| rules.mode(mode));
        self.read_every(match mode {
            InputMode::Touch => READ_TOUCH,
            InputMode::Pointer => READ_POINTER,
        });
    }

    fn read_text_input(&self) {
        let mut dirty_quick_paste = false;
        let mut dirty_wing = false;
        for event in self.0.compositor.take_text_input() {
            match event {
                TextInputEvent::Changed(active) => {
                    self.0.text_input_active.set(active);
                    self.0.keyboard.reset_gestures();
                    let had_candidates = self.0.has_candidates.replace(false);
                    if had_candidates {
                        self.0.keyboard.set_candidates(Candidates::default());
                        if self.effective_mode() == OskMode::Floating {
                            self.reposition_satellites_only();
                        }
                    }
                    if !active {
                        self.0.compositor_quick_paste_eligible.set(false);
                        self.0.quick_paste_generation.set(0);
                        self.0.has_preedit.set(false);
                        self.0.keyboard.set_preedit_active(false);
                        self.0.pending_quick_paste.set(None);
                        self.0.keyboard.set_quick_paste(None);
                    }
                    if active && self.0.stylus_active.get() && self.0.tablet_cfg.borrow().keyboard.stylus_suppress_osk {
                        dirty_quick_paste = true;
                        continue;
                    }
                    self.decide(|rules| rules.text_input(active));
                    dirty_quick_paste = true;
                }
                TextInputEvent::Tapped => {
                    self.0.keyboard.reset_gestures();
                    if self.0.stylus_active.get() && self.0.tablet_cfg.borrow().keyboard.stylus_suppress_osk {
                        continue;
                    }
                    self.decide(Rules::tapped);
                }
                TextInputEvent::Commands(commands) => {
                    self.0.last_commands.set(Some(commands));
                    self.0.keyboard.set_commands(commands);
                    dirty_quick_paste = true;
                }
                TextInputEvent::Candidates(candidates) => {
                    self.offer(candidates);
                    dirty_quick_paste = true;
                }
                TextInputEvent::Preedit(active) => {
                    self.0.has_preedit.set(active);
                    self.0.keyboard.set_preedit_active(active);
                    dirty_quick_paste = true;
                }
                TextInputEvent::QuickPasteEligible {
                    eligible,
                    generation,
                } => {
                    self.0
                        .compositor_quick_paste_eligible
                        .set(eligible && generation != 0);
                    self.0
                        .quick_paste_generation
                        .set(if eligible { generation } else { 0 });
                    dirty_quick_paste = true;
                }
                TextInputEvent::EdgePull { side, kind, y_px } => match kind {
                    EdgePullKind::ShortOsk => {
                        let hand = match side {
                            EdgeSide::Left => HandAnchor::Left,
                            EdgeSide::Right => HandAnchor::Right,
                        };
                        let metrics = MonitorMetrics::from_window(&self.0.window)
                            .unwrap_or_else(MonitorMetrics::tb375fc_2x);
                        let (sw, sh) = (metrics.logical_w, metrics.logical_h);
                        let yr = (f64::from(y_px) / f64::from(sh.max(1))).clamp(0.15, 0.96);
                        {
                            let mut cfg = self.0.tablet_cfg.borrow_mut();
                            // Edge inward pull always summons a one-handed pod on that side
                            if matches!(
                                cfg.keyboard.prototype,
                                PrototypePreset::Docked | PrototypePreset::ProtoC
                            ) {
                                cfg.keyboard.prototype = PrototypePreset::ProtoB;
                            }
                            cfg.keyboard.hand = hand;
                            let xr = match hand {
                                HandAnchor::Left => 0.02,
                                HandAnchor::Right => 0.98,
                            };
                            if sw >= sh {
                                cfg.keyboard.landscape_anchor_x = xr;
                                cfg.keyboard.landscape_anchor_y = yr;
                            } else {
                                cfg.keyboard.portrait_anchor_x = xr;
                                cfg.keyboard.portrait_anchor_y = yr;
                            }
                        }
                        self.sync_keyboard_from_config();
                        self.sync_tuner_controls();
                        self.decide(Rules::show_pinned);
                    }
                    EdgePullKind::LongRadial => {
                        let cb = self.0.on_edge_radial.borrow().clone();
                        if let Some(cb) = cb {
                            cb(side, y_px);
                        }
                    }
                },
                TextInputEvent::GripHint(side) => {
                    let prev_grip = self.0.last_grip.replace(side);
                    if prev_grip != side && self.0.tuner_open.get() {
                        self.sync_tuner_controls();
                    }
                    if self.0.tablet_cfg.borrow().keyboard.grip_auto_side
                        && !self.0.keyboard.is_revealed()
                    {
                        let next_hand = match side {
                            GripSide::Left => Some(HandAnchor::Left),
                            GripSide::Right => Some(HandAnchor::Right),
                            GripSide::Unknown | GripSide::Both => None,
                        };
                        if let Some(hand) = next_hand {
                            let mut cfg = self.0.tablet_cfg.borrow_mut();
                            if cfg.keyboard.hand != hand {
                                cfg.keyboard.hand = hand;
                                let xr = match hand {
                                    HandAnchor::Left => 0.02,
                                    HandAnchor::Right => 0.98,
                                };
                                cfg.keyboard.landscape_anchor_x = xr;
                                cfg.keyboard.portrait_anchor_x = xr;
                                drop(cfg);
                                self.sync_keyboard_from_config();
                            }
                        }
                    }
                }
                TextInputEvent::InputDeviceHint { stylus } => {
                    self.0.stylus_active.set(stylus);
                    if stylus && self.0.tablet_cfg.borrow().keyboard.stylus_suppress_osk {
                        self.decide(Rules::stylus_suppress);
                    }
                }
                TextInputEvent::CursorRect(rect) => {
                    if self.0.cursor_rect.replace(rect) != rect
                        && self.0.keyboard.is_revealed()
                        && self.effective_mode() == OskMode::Floating
                        && self.0.tablet_cfg.borrow().keyboard.cursor_auto_dodge
                    {
                        self.apply_presentation();
                    }
                }
                TextInputEvent::FocusContext {
                    generation,
                    app_id,
                    is_terminal,
                    is_secret,
                } => {
                    let prev_mode = self.effective_mode();
                    let mut focus = self.0.focus.borrow_mut();
                    let changed = focus.app_id != app_id
                        || focus.is_terminal != is_terminal
                        || focus.is_secret != is_secret;
                    focus.generation = generation;
                    focus.app_id = app_id;
                    focus.is_terminal = is_terminal;
                    focus.is_secret = is_secret;
                    drop(focus);
                    if changed {
                        dirty_wing = true;
                        if self.effective_mode() != prev_mode {
                            self.sync_keyboard_from_config();
                            self.apply_presentation();
                        }
                    }
                }
            }
        }
        if dirty_wing {
            self.rebuild_wing_chips();
            if self.0.wing_open.get() {
                self.reposition_satellites_only();
            }
        }
        if dirty_quick_paste {
            self.sync_quick_paste();
        }
    }

    fn offer(&self, candidates: Candidates) {
        if self.0.keyboard.is_revealed() {
            let has = !candidates.texts.is_empty();
            let had = self.0.has_candidates.replace(has);
            self.0.keyboard.set_candidates(candidates);
            if had != has && self.effective_mode() == OskMode::Floating {
                self.reposition_satellites_only();
            }
        }
    }

    fn sync_quick_paste(&self) {
        let inner = &self.0;
        let items = inner.clipboard.items();
        let newest = items.first();
        let is_text = newest.is_some_and(|item| item.kind == crate::clipboard_history::Kind::Text);
        let eligible = inner.keyboard.is_revealed()
            && quick_paste_eligible(
                inner.text_input_active.get(),
                inner.compositor_quick_paste_eligible.get(),
                inner.last_commands.get(),
                inner.clipboard.enabled(),
                inner.clipboard.action_locked(),
                inner.has_candidates.get(),
                inner.has_preedit.get(),
                is_text,
            );
        if !eligible {
            inner.pending_quick_paste.set(None);
            inner.keyboard.set_quick_paste(None);
            return;
        }
        let Some(item) = newest else {
            inner.pending_quick_paste.set(None);
            inner.keyboard.set_quick_paste(None);
            return;
        };
        if inner.dismissed_clipboard_id.get() == Some(item.id) {
            inner.pending_quick_paste.set(None);
            inner.keyboard.set_quick_paste(None);
            return;
        }
        match format_quick_paste_chip(&item.preview, QUICK_PASTE_MAX_CHARS) {
            Some(label) => {
                inner.pending_quick_paste.set(Some(item.id));
                inner.keyboard.set_quick_paste(Some(&label));
            }
            None => {
                inner.pending_quick_paste.set(None);
                inner.keyboard.set_quick_paste(None);
            }
        }
    }

    fn trigger_quick_paste(&self) {
        let inner = &self.0;
        let Some(item_id) = inner.pending_quick_paste.get() else {
            return;
        };
        let still_eligible = inner.keyboard.is_revealed()
            && quick_paste_eligible(
                inner.text_input_active.get(),
                inner.compositor_quick_paste_eligible.get(),
                inner.last_commands.get(),
                inner.clipboard.enabled(),
                inner.clipboard.action_locked(),
                inner.has_candidates.get(),
                inner.has_preedit.get(),
                true,
            );
        if !still_eligible {
            self.sync_quick_paste();
            return;
        }
        let generation = inner.quick_paste_generation.get();
        if generation == 0 {
            self.sync_quick_paste();
            return;
        }
        inner.dismissed_clipboard_id.set(Some(item_id));
        inner.pending_quick_paste.set(None);
        inner.keyboard.set_quick_paste(None);
        let Some(selection_token) = inner.clipboard.pick_for_quick_paste(item_id) else {
            self.sync_quick_paste();
            return;
        };
        inner.compositor.quick_paste(generation, selection_token);
    }

    fn read_every(&self, interval: Duration) {
        let weak = Rc::downgrade(&self.0);
        let timer = glib::timeout_add_local(interval, move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            Osk(inner).read_text_input();
            glib::ControlFlow::Continue
        });
        cancel(&self.0.reader);
        self.0.reader.replace(Some(timer));
    }

    fn decide(&self, rule: impl FnOnce(&mut Rules) -> Decision) {
        let mut rules = self.0.rules.get();
        let decision = rule(&mut rules);
        self.0.rules.set(rules);
        match decision {
            Decision::Show => self.show(),
            Decision::HideSoon => self.hide_soon(),
            Decision::Hide => self.hide(),
            Decision::Stay => {}
        }
    }

    fn show(&self) {
        let inner = &self.0;
        cancel(&inner.hide_timer);
        self.apply_presentation();
        inner.sources.refresh();
        if !inner.window.is_visible() {
            inner.window.present();
        }
        if !inner.keyboard.is_revealed() {
            inner.keyboard.reveal();
            inner.compositor.show_candidates(true);
            self.read_every(READ_TYPING);
        }
        self.reposition_satellites_only();
        self.sync_quick_paste();
        self.apply_input_region();
        let mode = self.effective_mode();
        let (fill, centered) = insets_for(mode, inner.keyboard.heights().1);
        set_insets(fill, centered);
        self.notify_visibility(true);
    }

    fn hide_soon(&self) {
        let inner = &self.0;
        if inner.hide_timer.borrow().is_some() || !inner.keyboard.is_revealed() {
            return;
        }
        let weak = Rc::downgrade(inner);
        let timer = glib::timeout_add_local_once(HIDE_DELAY, move || {
            if let Some(inner) = weak.upgrade() {
                inner.hide_timer.take();
                Osk(inner).decide(Rules::hide_delay_passed);
            }
        });
        inner.hide_timer.replace(Some(timer));
    }

    fn hide(&self) {
        let inner = &self.0;
        cancel(&inner.hide_timer);
        self.flush_save();
        inner.has_candidates.set(false);
        inner.pending_quick_paste.set(None);
        inner.keyboard.set_quick_paste(None);
        inner.wing_ui.container.set_visible(false);
        inner.tuner_ui.container.set_visible(false);
        self.notify_visibility(false);
        if !inner.keyboard.is_revealed() {
            return;
        }
        inner.keyboard.conceal();
        inner.compositor.show_candidates(false);
        self.read_every(READ_TOUCH);
        self.apply_input_region();
        set_insets(0, 0);
    }
}

fn build_wing_ui() -> WingUi {
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .css_classes(["osk-satellite-wing"])
        .visible(false)
        .build();
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let title = gtk::Label::builder()
        .label("⚡ 快捷")
        .css_classes(["osk-wing-title"])
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    let dir_btn = gtk::Button::builder()
        .label("自动")
        .css_classes(["osk-tuner-seg"])
        .focusable(false)
        .tooltip_text("切换外挂方向（零位移）")
        .build();
    header.append(&title);
    header.append(&dir_btn);
    container.append(&header);

    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .row_spacing(4)
        .column_spacing(4)
        .homogeneous(false)
        .max_children_per_line(6)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&flow)
        .build();
    container.append(&scroller);

    WingUi {
        container,
        title,
        dir_btn,
        flow,
    }
}

fn build_tuner_ui() -> TunerUi {
    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["osk-tuner-panel"])
        .visible(false)
        .build();
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .build();
    let title = gtk::Label::builder()
        .label("🎛 键盘形态与尺寸实时调节")
        .css_classes(["osk-tuner-title"])
        .xalign(0.0)
        .hexpand(true)
        .build();
    let reset_btn = gtk::Button::builder()
        .label("恢复默认")
        .css_classes(["osk-tuner-reset"])
        .focusable(false)
        .build();
    header.append(&title);
    header.append(&reset_btn);
    container.append(&header);

    let proto_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .homogeneous(true)
        .build();
    let proto_presets = [
        PrototypePreset::ProtoB,
        PrototypePreset::ProtoA,
        PrototypePreset::ProtoC,
        PrototypePreset::Docked,
    ];
    let proto_btns = proto_presets.map(|p| {
        let btn = gtk::Button::builder()
            .label(p.short_label())
            .css_classes(["osk-tuner-seg"])
            .focusable(false)
            .build();
        proto_row.append(&btn);
        (p, btn)
    });
    container.append(&proto_row);

    // Quick 5-zone snap row + one-tap detected-grip snap
    let snap_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(3)
        .homogeneous(true)
        .build();
    let snap_btns = QuickSnapPreset::ALL.map(|preset| {
        let btn = gtk::Button::builder()
            .label(preset.label())
            .css_classes(["osk-tuner-seg"])
            .focusable(false)
            .tooltip_text("一键就位悬浮键盘")
            .build();
        snap_row.append(&btn);
        (preset, btn)
    });
    let smart_snap_btn = gtk::Button::builder()
        .label("🤚归位")
        .css_classes(["osk-tuner-seg"])
        .focusable(false)
        .tooltip_text("按当前握持手侧与光标位置智能一键归位")
        .build();
    snap_row.append(&smart_snap_btn);
    container.append(&snap_row);

    // Opt-in automatic movement toggles (OFF by default so keyboard never jumps uninvited)
    let auto_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .homogeneous(true)
        .build();
    let grip_auto_btn = gtk::Button::builder()
        .label("自动跟手")
        .css_classes(["osk-tuner-seg"])
        .focusable(false)
        .tooltip_text("开启后在唤起键盘前根据触摸侧自动切换左右手（默认关闭，位置锁定）")
        .build();
    let dodge_auto_btn = gtk::Button::builder()
        .label("自动避让光标")
        .css_classes(["osk-tuner-seg"])
        .focusable(false)
        .tooltip_text("开启后当输入光标被遮挡时自动上下避让（默认关闭，位置锁定）")
        .build();
    auto_row.append(&grip_auto_btn);
    auto_row.append(&dodge_auto_btn);
    container.append(&auto_row);

    let dir_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(3)
        .homogeneous(true)
        .build();
    let dirs = [
        WingDirection::Auto,
        WingDirection::Inner,
        WingDirection::Top,
        WingDirection::Bottom,
        WingDirection::Left,
        WingDirection::Right,
    ];
    let dir_btns = dirs.map(|d| {
        let btn = gtk::Button::builder()
            .label(d.short_label())
            .css_classes(["osk-tuner-seg"])
            .focusable(false)
            .build();
        dir_row.append(&btn);
        (d, btn)
    });
    container.append(&dir_row);

    let sliders_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(5)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&sliders_box)
        .build();
    container.append(&scroller);

    let mk_slider = |name: &str, min: f64, max: f64, step: f64| {
        let row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .build();
        let lbl = gtk::Label::builder()
            .label(name)
            .css_classes(["osk-tuner-label"])
            .width_chars(6)
            .xalign(0.0)
            .build();
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, min, max, step);
        scale.set_draw_value(false);
        scale.set_hexpand(true);
        scale.set_focusable(false);
        let val = gtk::Label::builder()
            .label("")
            .css_classes(["osk-tuner-val"])
            .width_chars(6)
            .xalign(1.0)
            .build();
        row.append(&lbl);
        row.append(&scale);
        row.append(&val);
        sliders_box.append(&row);
        (scale, val)
    };

    let (width_scale, width_val) = mk_slider("宽度", MIN_WIDTH_MM, MAX_WIDTH_MM, 1.0);
    let (row_scale, row_val) = mk_slider(
        "行高",
        f64::from(MIN_ROW_HEIGHT_PX),
        f64::from(MAX_ROW_HEIGHT_PX),
        1.0,
    );
    let (palm_scale, palm_val) = mk_slider("护掌区", MIN_PALM_GUARD_MM, MAX_PALM_GUARD_MM, 1.0);
    let (hz_scale, hz_val) = mk_slider("摇杆Hz", MIN_JOYSTICK_HZ, MAX_JOYSTICK_HZ, 1.0);
    let (opacity_scale, opacity_val) = mk_slider(
        "透明度",
        MIN_OPACITY * 100.0,
        MAX_OPACITY * 100.0,
        1.0,
    );

    TunerUi {
        container,
        reset_btn,
        proto_btns,
        snap_btns,
        smart_snap_btn,
        grip_auto_btn,
        dodge_auto_btn,
        dir_btns,
        width_scale,
        width_val,
        row_scale,
        row_val,
        palm_scale,
        palm_val,
        hz_scale,
        hz_val,
        opacity_scale,
        opacity_val,
        syncing: Cell::new(false),
    }
}

fn cancel(timer: &RefCell<Option<glib::SourceId>>) {
    if let Some(timer) = timer.take() {
        timer.remove();
    }
}

fn next_source(sources: &InputSources) -> Option<String> {
    let list = sources.sources();
    let current = sources.current()?;
    let index = list.iter().position(|source| source.id == current.id)?;
    list.get((index + 1) % list.len())
        .map(|source| source.id.clone())
}

/// 셸의 창이 키보드를 피하는 법
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Avoid {
    Centered,
    Fill,
}

#[derive(Default)]
struct Inset {
    fill_height: i32,
    centered_height: i32,
    windows: Vec<(glib::WeakRef<gtk::ApplicationWindow>, Avoid)>,
}

impl Inset {
    fn height_for(&self, how: Avoid) -> i32 {
        match how {
            Avoid::Fill => self.fill_height,
            Avoid::Centered => self.centered_height,
        }
    }
}

fn insets_for(mode: OskMode, panel_height: i32) -> (i32, i32) {
    match mode {
        OskMode::Docked => (panel_height, panel_height),
        OskMode::Floating | OskMode::Split => (0, 0),
    }
}

thread_local! {
    static INSET: RefCell<Inset> = RefCell::default();
}

pub fn avoid_keyboard(window: &gtk::ApplicationWindow, how: Avoid) {
    let height = INSET.with(|inset| {
        let mut inset = inset.borrow_mut();
        inset
            .windows
            .retain(|(window, _)| window.upgrade().is_some());
        inset.windows.push((window.downgrade(), how));
        inset.height_for(how)
    });
    place(window, how, height);
}

fn set_insets(fill_height: i32, centered_height: i32) {
    let windows: Vec<(gtk::ApplicationWindow, Avoid, i32)> = INSET.with(|inset| {
        let mut inset = inset.borrow_mut();
        if inset.fill_height == fill_height && inset.centered_height == centered_height {
            return Vec::new();
        }
        inset.fill_height = fill_height;
        inset.centered_height = centered_height;
        inset
            .windows
            .retain(|(window, _)| window.upgrade().is_some());
        inset
            .windows
            .iter()
            .filter_map(|(window, how)| {
                window
                    .upgrade()
                    .map(|window| (window, *how, inset.height_for(*how)))
            })
            .collect()
    });
    for (window, how, height) in windows {
        place(&window, how, height);
    }
}

fn place(window: &gtk::ApplicationWindow, how: Avoid, height: i32) {
    match placement(how, height) {
        Placement::Fill { bottom } => window.set_margin(Edge::Bottom, bottom),
        Placement::Raised { bottom } => {
            window.set_anchor(Edge::Bottom, true);
            window.set_exclusive_zone(-1);
            window.set_margin(Edge::Bottom, bottom);
        }
        Placement::Centered => {
            window.set_anchor(Edge::Bottom, false);
            window.set_exclusive_zone(0);
            window.set_margin(Edge::Bottom, 0);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Placement {
    Fill { bottom: i32 },
    Raised { bottom: i32 },
    Centered,
}

fn placement(how: Avoid, keyboard: i32) -> Placement {
    match how {
        Avoid::Fill => Placement::Fill { bottom: keyboard },
        Avoid::Centered if keyboard > 0 => Placement::Raised {
            bottom: keyboard + DIALOG_GAP,
        },
        Avoid::Centered => Placement::Centered,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_shift_invariant_holds_across_all_wing_directions_and_tuner_states() {
        let screen = (1472, 920);
        let kb = Rect {
            x: 1072,
            y: 590,
            w: 388,
            h: 310,
        };
        for wing_open in [false, true] {
            for tuner_open in [false, true] {
                for dir in [
                    WingDirection::Auto,
                    WingDirection::Inner,
                    WingDirection::Top,
                    WingDirection::Bottom,
                    WingDirection::Left,
                    WingDirection::Right,
                ] {
                    let layout = compute_zero_shift_layout(
                        screen,
                        kb,
                        wing_open,
                        dir,
                        tuner_open,
                        HandAnchor::Right,
                    );
                    // Main keyboard anchor and size MUST NOT shift by even 1px
                    assert_eq!(layout.kb, kb);
                    if let Some(wr) = layout.wing {
                        assert!(wr.x >= FLOATING_MARGIN_X);
                        assert!(wr.x + wr.w <= screen.0 - FLOATING_MARGIN_X);
                        assert!(wr.y >= FLOATING_MARGIN_TOP);
                        assert!(wr.y + wr.h <= screen.1 - FLOATING_MARGIN_BOTTOM);
                    }
                    if let Some(tr) = layout.tuner {
                        assert!(tr.x >= FLOATING_MARGIN_X);
                        assert!(tr.x + tr.w <= screen.0 - FLOATING_MARGIN_X);
                        assert!(tr.y >= FLOATING_MARGIN_TOP);
                        assert!(tr.y + tr.h <= screen.1 - FLOATING_MARGIN_BOTTOM);
                    }
                }
            }
        }
    }

    #[test]
    fn wing_auto_prefers_inner_side_for_right_and_left_hand_pods() {
        let screen = (1472, 920);
        let kb_right = Rect {
            x: 1072,
            y: 590,
            w: 388,
            h: 310,
        };
        let wr = resolve_wing_rect(screen, kb_right, WingDirection::Auto, HandAnchor::Right);
        assert!(wr.y + wr.h <= kb_right.y);
        assert!(!wr.intersects(kb_right));

        let kb_left = Rect {
            x: 12,
            y: 590,
            w: 388,
            h: 310,
        };
        let wl = resolve_wing_rect(screen, kb_left, WingDirection::Auto, HandAnchor::Left);
        assert!(wl.y + wl.h <= kb_left.y);
        assert!(!wl.intersects(kb_left));

        // When keyboard is near the top edge, Auto falls back to inner side (Left for Right hand)
        let kb_top = Rect {
            x: 1072,
            y: 50,
            w: 388,
            h: 310,
        };
        let wt = resolve_wing_rect(screen, kb_top, WingDirection::Auto, HandAnchor::Right);
        assert!(wt.x + wt.w <= kb_top.x);
        assert!(!wt.intersects(kb_top));

        // On compact screens where Top wing would block an open Tuner, Auto falls back to Inner
        // so both Wing and Tuner fit without overlapping `kb`.
        let compact = (920, 720);
        let kb_compact = Rect {
            x: 240,
            y: 370,
            w: 440,
            h: 330,
        };
        let joint = compute_zero_shift_layout(
            compact,
            kb_compact,
            true,
            WingDirection::Auto,
            true,
            HandAnchor::Right,
        );
        let wing = joint.wing.expect("wing present");
        let tuner = joint.tuner.expect("tuner fits alongside inner wing");
        assert!(!wing.intersects(kb_compact));
        assert!(!tuner.intersects(kb_compact));
        assert!(!tuner.intersects(wing));
    }

    #[test]
    fn wing_inner_falls_back_to_top_on_full_width_docked_keyboard() {
        let screen = (1472, 920);
        let kb_docked = Rect {
            x: 0,
            y: 600,
            w: 1472,
            h: 320,
        };
        let wr = resolve_wing_rect(screen, kb_docked, WingDirection::Inner, HandAnchor::Right);
        assert!(!wr.intersects(kb_docked));
        assert!(wr.y + wr.h <= kb_docked.y);
    }

    #[test]
    fn cursor_auto_dodge_moves_keyboard_out_of_cursor_overlap() {
        let kb = Rect {
            x: 1072,
            y: 580,
            w: 388,
            h: 300,
        };
        // Cursor far away -> no shift
        assert_eq!(cursor_dodge_top(920, kb, (200, 200, 2, 24)), 580);
        // Cursor inside keyboard -> dodges above cursor
        let dodged = cursor_dodge_top(920, kb, (1120, 640, 2, 24));
        assert!(dodged + kb.h <= 640);
    }

    #[test]
    fn input_region_unions_keyboard_wing_and_tuner_and_preserves_split_gap() {
        let gap = Some((22.0 / 64.0, 38.0 / 64.0));
        let wing = Some(Rect {
            x: 880,
            y: 590,
            w: 184,
            h: 300,
        });
        let tuner = Some(Rect {
            x: 1072,
            y: 260,
            w: 296,
            h: 316,
        });
        let rects = input_rects(
            OskMode::Split,
            0,
            0,
            12,
            1472,
            360,
            gap,
            false,
            88,
            false,
            wing,
            tuner,
        );
        assert_eq!(rects.len(), 4);
        assert_eq!(rects[2], (880, 590, 184, 300));
        assert_eq!(rects[3], (1072, 260, 296, 316));
    }

    #[test]
    fn quick_snap_presets_and_smart_grip_snap_cover_corners_and_avoid_low_cursor() {
        assert_eq!(
            QuickSnapPreset::LeftBottom.target(),
            (0.02, 0.92, Some(HandAnchor::Left))
        );
        assert_eq!(
            QuickSnapPreset::RightTop.target(),
            (0.98, 0.14, Some(HandAnchor::Right))
        );
        assert_eq!(QuickSnapPreset::CenterBottom.target(), (0.50, 0.92, None));
        assert!(QuickSnapPreset::RightBottom.matches(0.96, 0.90));
        assert!(!QuickSnapPreset::RightBottom.matches(0.04, 0.90));

        // Left grip with upper-half cursor -> LeftBottom
        assert_eq!(
            resolve_smart_grip_snap(
                GripSide::Left,
                HandAnchor::Right,
                0.92,
                Some((200, 200, 2, 24)),
                1227,
            ),
            QuickSnapPreset::LeftBottom
        );
        // Right grip with bottom-area cursor -> RightTop (avoids covering bottom editor line)
        assert_eq!(
            resolve_smart_grip_snap(
                GripSide::Right,
                HandAnchor::Right,
                0.92,
                Some((900, 1050, 2, 24)),
                1227,
            ),
            QuickSnapPreset::RightTop
        );
        // Unknown grip toggles opposite hand while preserving top/bottom preference
        assert_eq!(
            resolve_smart_grip_snap(GripSide::Unknown, HandAnchor::Left, 0.20, None, 1227),
            QuickSnapPreset::RightTop
        );
    }

    #[test]
    fn floating_on_demand_candidates_add_zero_shift_input_rect_above_panel() {
        let without = input_rects(
            OskMode::Floating,
            900,
            500,
            BAR_HEIGHT,
            518,
            212,
            None,
            false,
            36,
            false,
            None,
            None,
        );
        assert_eq!(without, vec![(900, 500 + BAR_HEIGHT, 518, 212)]);

        let with = input_rects(
            OskMode::Floating,
            900,
            500,
            BAR_HEIGHT,
            518,
            212,
            None,
            false,
            36,
            true,
            None,
            None,
        );
        assert_eq!(
            with,
            vec![
                (900, 500, 518, BAR_HEIGHT),
                (900, 500 + BAR_HEIGHT, 518, 212),
            ]
        );
    }

    #[test]
    fn top_satellite_clears_floating_candidate_strip() {
        for (sw, sh, kb_x, kb_y, kb_w, kb_h) in [
            // 2.0x logical (1472x920)
            (1472, 920, 920, 620, 520, 224),
            // 1.5x logical (1963x1227)
            (1963, 1227, 1240, 820, 690, 280),
        ] {
            let panel = Rect {
                x: kb_x,
                y: kb_y,
                w: kb_w,
                h: kb_h,
            };
            let cand = Rect {
                x: kb_x,
                y: kb_y - BAR_HEIGHT,
                w: kb_w,
                h: BAR_HEIGHT,
            };
            let anchor = satellite_anchor_rect(panel, OskMode::Floating, true);
            let layout = compute_zero_shift_layout(
                (sw, sh),
                anchor,
                true,
                WingDirection::Top,
                true,
                HandAnchor::Right,
            );
            let wing = layout.wing.expect("top wing placed");
            assert!(
                wing.y + wing.h <= cand.y,
                "top wing ({wing:?}) overlapped floating candidate strip ({cand:?})"
            );
            let tuner = layout.tuner.expect("tuner placed");
            let overlaps_cand = tuner.x < cand.x + cand.w
                && tuner.x + tuner.w > cand.x
                && tuner.y < cand.y + cand.h
                && tuner.y + tuner.h > cand.y;
            assert!(
                !overlaps_cand,
                "tuner ({tuner:?}) overlapped floating candidate strip ({cand:?})"
            );
        }

        // Regression for mid-left right-hand pod where top/inner/opposite-top all collide with
        // the expanded candidate anchor, while the outer right side is free.
        let panel = Rect {
            x: 200,
            y: 364,
            w: 388,
            h: 212,
        };
        let cand = Rect {
            x: 200,
            y: 364 - BAR_HEIGHT,
            w: 388,
            h: BAR_HEIGHT,
        };
        let anchor = satellite_anchor_rect(panel, OskMode::Floating, true);
        let layout = compute_zero_shift_layout(
            (1472, 920),
            anchor,
            false,
            WingDirection::Auto,
            true,
            HandAnchor::Right,
        );
        let tuner = layout.tuner.expect("tuner placed in free outer-right area");
        assert!(!tuner.intersects(cand), "tuner ({tuner:?}) overlapped candidate strip ({cand:?})");
        assert!(!tuner.intersects(panel), "tuner ({tuner:?}) overlapped panel ({panel:?})");
    }

    #[test]
    fn shell_windows_move_above_the_keyboard_and_back() {
        assert_eq!(
            placement(Avoid::Centered, 328),
            Placement::Raised { bottom: 344 }
        );
        assert_eq!(placement(Avoid::Fill, 328), Placement::Fill { bottom: 328 });
        assert_eq!(placement(Avoid::Centered, 0), Placement::Centered);
        assert_eq!(placement(Avoid::Fill, 0), Placement::Fill { bottom: 0 });
    }

    #[test]
    fn only_docked_mode_reserves_shell_insets() {
        assert_eq!(insets_for(OskMode::Docked, 328), (328, 328));
        assert_eq!(insets_for(OskMode::Floating, 328), (0, 0));
        assert_eq!(insets_for(OskMode::Split, 328), (0, 0));
    }

    #[test]
    fn quick_paste_is_strictly_fail_closed_for_passwords_terminals_lock_and_composition() {
        let normal = Some(Commands {
            cut: true,
            copy: true,
            paste: true,
        });
        let password = Some(Commands {
            cut: false,
            copy: false,
            paste: true,
        });
        assert!(quick_paste_eligible(true, true, normal, true, false, false, false, true));
        assert!(!quick_paste_eligible(false, true, normal, true, false, false, false, true));
        assert!(!quick_paste_eligible(true, false, normal, true, false, false, false, true));
        assert!(!quick_paste_eligible(true, true, None, true, false, false, false, true));
        assert!(!quick_paste_eligible(true, true, password, true, false, false, false, true));
        assert!(!quick_paste_eligible(true, true, normal, true, true, false, false, true));
        assert!(!quick_paste_eligible(true, true, normal, true, false, true, false, true));
        assert!(!quick_paste_eligible(true, true, normal, true, false, false, true, true));
    }

    #[test]
    fn quick_paste_chip_formats_single_line_and_truncates_utf8_safely() {
        assert_eq!(format_quick_paste_chip("  \n\t ", 18), None);
        assert_eq!(
            format_quick_paste_chip("hello\n  world\u{7}", 18).as_deref(),
            Some("📋 hello world")
        );
        let cjk = "这是一段很长的剪贴板测试文本内容用于验证截断";
        let formatted = format_quick_paste_chip(cjk, 8).unwrap();
        assert!(formatted.starts_with("📋 "));
        assert!(formatted.ends_with('…'));
        assert_eq!(formatted.chars().count(), 10);
    }
}

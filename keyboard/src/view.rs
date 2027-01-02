// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 화면 키보드의 GTK 위젯 (iPadOS 키보드). 키는 46칸 격자(layout.rs)에 놓고, 누르기는 격자 하나가 받아 손가락마다
//! 따로 따라간다. 빨리 칠 때는 앞 손가락을 떼기 전에 다음 키를 누르기 때문이다(GTK의 제스처는 손가락 하나만 본다).
//!
//! - 글자 키는 뗄 때 보낸다. 누르는 동안 키 위에 글자 미리 보기가 뜨고, 다른 글자 키로 밀면 그 키를 친다(iPadOS).
//! - 지우기와 Shift는 누를 때 한다. 지우기는 누르고 있으면 0.5초 뒤부터 1초에 10번 되풀이한다.
//! - 다른 키(Return, 스페이스, 쪽 바꾸기, 지구본, 키보드 가리기)는 누른 키에서 뗄 때 한다. 밀어서 벗어나면 그만둔다.
//! - 키 사이의 틈과 들여쓴 자리를 눌러도 가장 가까운 키다. 키는 키보드 포커스를 받지 않는다(포커스를 가진 글 칸이
//!   포커스를 지킨다).
//! - 키마다 접근성 역할(단추)과 이름이 있다. 접근성 동작은 없다: 화면 키보드는 사람만 누른다
//! - 후보(셸의 창에만): 입력기의 후보가 있으면 단축 줄의 빈 곳에 한 줄로 보이고, 오른쪽 끝의 단추로 글자판 자리에
//!   펼친다(candidates.rs). 후보가 없어지거나 키보드가 들어가면 접는다
//! - 단축 줄(셸의 창에만): 키 줄 위의 줄이고 왼쪽 끝에 오려두기, 복사하기, 붙여넣기 단추가 있다(iPadOS 26). 기능 키처럼 누른
//!   단추에서 뗄 때 한다. 잠금·로그인 화면의 키보드에는 없다: 클립보드에 닿는 길을 두지 않는다

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use bunt_i18n::{Sources, Translations};
use gtk4::{self as gtk, gdk, glib, graphene, prelude::*};

use crate::{
    KeySink, OskMode,
    board::{Board, Output},
    candidates::{CandidateView, Candidates},
    fcitx::{candidate_language, console_keys_of, script_of},
    joystick::{JoystickMode, NavPuck},
    layout::{
        self, Action, COLUMNS, COMPACT_COLUMNS, Commands, Face, Icon, Key, Script, Slot, Special,
        Strip,
    },
};

const TRANSLATIONS: &Sources = &[
    ("ko", include_str!("../../i18n/ko/bunt-keyboard.ftl")),
    ("en", include_str!("../../i18n/en/bunt-keyboard.ftl")),
    (
        "zh-Hans",
        include_str!("../../i18n/zh-Hans/bunt-keyboard.ftl"),
    ),
];
/// 키보드 모양. 앱의 CSS(theme/tokens.css 포함)는 앱이 먼저 읽는다
const STYLE: &str = include_str!("../data/keyboard.css");

/// 판의 안쪽 여백과 키 둘레의 여백 (keyboard.css의 var(--space-1))
const PANEL_PADDING: i32 = 4;
const KEY_MARGIN: i32 = 4;
/// 지우기를 누르고 있으면 되풀이하기까지와 그 간격 (iPadOS)
const REPEAT_DELAY: Duration = Duration::from_millis(500);
const REPEAT_INTERVAL: Duration = Duration::from_millis(100);
/// 글자 키를 길게 눌러 보조 기호로 전환하는 대기 시간
const LONG_PRESS_DELAY: Duration = Duration::from_millis(380);
/// 스페이스 막대 좌우 커서 슬라이드 시작 임계값과 한 칸 이동 거리(논리 픽셀)
const SPACE_SLIDE_START_PX: f32 = 18.0;
const SPACE_SLIDE_STEP_PX: f32 = 24.0;
/// 글자 키 아래로 쓸어 내리기(flick-down) 보조 기호 임계값(논리 픽셀)
const FLICK_DOWN_PX: f32 = 24.0;
/// 지우기 되풀이의 상한(20초). 손가락을 뗀 이벤트를 놓치면(창이 사라지는 등) 끝없이 지우지 않게 한다. 시험은 짧게 본다
const MAX_REPEATS: u32 = if cfg!(test) { 5 } else { 200 };
/// 미리 보기 풍선의 크기(키에 견준 배수)와 키 사이의 틈
const PREVIEW_WIDTH: f32 = 1.5;
const PREVIEW_HEIGHT: f32 = 1.2;
const PREVIEW_GAP: f32 = 4.0;
/// 줄 높이: 화면 높이의 이 비율을 이 범위 안에서 쓴다. 가장 작아도 키가 44px이다(HIG의 누를 영역)
const ROW_SHARE: f64 = 0.085;
const MIN_ROW: i32 = 52;
const MAX_ROW: i32 = 80;
/// 스케일(0.75x–1.35x) 적용 시 줄 높이 상하한
const MIN_SCALED_ROW: i32 = 36;
const MAX_SCALED_ROW: i32 = 108;
/// 단축 줄의 높이. 줄 전체가 단추의 누를 자리다. HIG의 누를 영역 44px보다 조금 크다
pub const BAR_HEIGHT: i32 = 48;
/// 셸 창 전용 상단 도구 막대 높이 (크기/모드/드래그/숨기기)
pub const TOOLBAR_HEIGHT: i32 = 36;
/// 셸 창 전용 하단 触屏摇杆控制条高度
pub const NAV_STRIP_HEIGHT: i32 = 48;

/// 单手键盘贴边侧（控制 Prototype B 护掌列与摇杆镜像方向）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HandSide {
    Left,
    #[default]
    Right,
}
/// 연속 크기 조절 범위 및 S/M/L 프리셋
pub const MIN_SCALE: f64 = 0.75;
pub const MAX_SCALE: f64 = 1.35;
pub const SCALE_SMALL: f64 = 0.85;
pub const SCALE_MEDIUM: f64 = 1.00;
pub const SCALE_LARGE: f64 = 1.20;
/// 단축 줄의 자리 ([`Placed`]의 줄 번호). 키 줄은 0~3이다
const BAR_ROW: usize = 4;
/// 기능 키 그림의 크기
const ICON_SIZE: i32 = 22;
/// 미끄러져 나오고 들어가는 시간 (tokens.css의 --duration)
const SLIDE: u32 = 200;

/// 스페이스 막대 가로 드래그로부터 커서 이동 스텝(음수=왼쪽, 양수=오른쪽), 새 기준 x, 슬라이드 활성 여부를 계산한다
pub fn space_slide_steps(
    anchor_x: f32,
    current_x: f32,
    active: bool,
    start_px: f32,
    step_px: f32,
) -> (i32, f32, bool) {
    if !anchor_x.is_finite()
        || !current_x.is_finite()
        || !start_px.is_finite()
        || !step_px.is_finite()
        || start_px <= 0.0
        || step_px <= 0.0
    {
        return (0, if anchor_x.is_finite() { anchor_x } else { 0.0 }, active);
    }
    let dx = current_x - anchor_x;
    if !active {
        if dx.abs() < start_px {
            return (0, anchor_x, false);
        }
        let step = if dx > 0.0 { 1 } else { -1 };
        return (step, current_x, true);
    }
    let steps = ((dx / step_px).trunc() as i32).clamp(-16, 16);
    let new_anchor = anchor_x + steps as f32 * step_px;
    (steps, new_anchor, true)
}

fn is_flick_down(start: graphene::Point, current: graphene::Point) -> bool {
    let dx = current.x() - start.x();
    let dy = current.y() - start.y();
    dx.is_finite() && dy.is_finite() && dy >= FLICK_DOWN_PX && dy >= dx.abs() * 1.5
}

/// 스케일 값을 허용 범위(0.75x–1.35x)로 제한한다. 비유한 숫자는 1.00x로 돌려놓는다
pub fn clamp_scale(scale: f64) -> f64 {
    if scale.is_finite() {
        scale.clamp(MIN_SCALE, MAX_SCALE)
    } else {
        SCALE_MEDIUM
    }
}

/// 현재 스케일에서 다음 프리셋(S -> M -> L -> S)을 고른다
pub fn next_scale_preset(scale: f64) -> f64 {
    let scale = clamp_scale(scale);
    if scale < 0.925 {
        SCALE_MEDIUM
    } else if scale < 1.10 {
        SCALE_LARGE
    } else {
        SCALE_SMALL
    }
}

/// 현재 스케일에 가장 가까운 프리셋 표시 글자
pub fn scale_preset_label(scale: f64) -> &'static str {
    let scale = clamp_scale(scale);
    if scale < 0.925 {
        "S"
    } else if scale < 1.10 {
        "M"
    } else {
        "L"
    }
}

/// 화면 높이(논리 픽셀)에 맞는 키 줄 하나의 높이
pub fn row_height(screen_height: i32) -> i32 {
    ((f64::from(screen_height) * ROW_SHARE).round() as i32).clamp(MIN_ROW, MAX_ROW)
}

/// 화면 높이와 사용자 스케일(0.75x–1.35x)을 반영한 키 줄 하나의 높이
pub fn scaled_row_height(screen_height: i32, scale: f64) -> i32 {
    let base = row_height(screen_height);
    let scale = clamp_scale(scale);
    if (scale - 1.0).abs() < 1e-6 {
        return base;
    }
    ((f64::from(base) * scale).round() as i32).clamp(MIN_SCALED_ROW, MAX_SCALED_ROW)
}

/// 판의 높이: 네 줄과 위아래 여백 (잠금·로그인 화면)
pub fn panel_height(row: i32) -> i32 {
    4 * row + 2 * PANEL_PADDING
}

/// 단축 줄이 있는 판의 높이 (셸의 창)
pub fn panel_with_bar_height(row: i32) -> i32 {
    panel_height(row) + BAR_HEIGHT
}

/// 맨 윗줄 키의 미리 보기 풍선이 단축 줄이 있는 판 위로 나가는 높이. 풍선은 단축 줄을 덮고 그 위로 나간다
#[allow(dead_code)]
pub fn preview_room(row: i32) -> i32 {
    preview_room_with_extra(row, 0)
}

fn preview_room_with_extra(row: i32, extra_top: i32) -> i32 {
    let key = (row - 2 * KEY_MARGIN) as f32;
    let bubble = (key * PREVIEW_HEIGHT).ceil() + PREVIEW_GAP;
    (bubble as i32 - PANEL_PADDING - BAR_HEIGHT - extra_top - KEY_MARGIN).max(0)
}

/// 悬浮单手舱(Floating) 的顶部透明区高度：至少容纳 48px 按需候选条，保证候选出现/消失时主键盘 0 px 位移
fn preview_room_floating(row: i32, extra_top: i32) -> i32 {
    let key = (row - 2 * KEY_MARGIN) as f32;
    let bubble = (key * PREVIEW_HEIGHT).ceil() + PREVIEW_GAP;
    (bubble as i32 - PANEL_PADDING - extra_top - KEY_MARGIN).max(BAR_HEIGHT)
}

/// 키보드를 어디에 두는지
pub enum Room {
    /// 키보드만 있는 창(셸의 bunt-osk): 판 위에 미리 보기 풍선이 뜰 투명한 띠를 둔다. 띠는 셸이 창의 입력 영역에서 뺀다.
    /// 판의 맨 위에 단축 줄이 있다
    Window,
    /// 다른 창 안(잠금·로그인 화면): 풍선은 그 창 전체를 덮는 겹치기(overlay)에 띄운다. 단축 줄이 없다
    Embedded(gtk::Overlay),
}

/// 격자에 놓인 키
struct Placed {
    /// 칸 전체(틈 포함). 누를 자리이고 접근성 단추이며, 그 안에 보이는 키가 있다
    slot: gtk::Box,
    key: Key,
    /// (줄, 시작 칸). 키를 다시 만들어도 같은 자리면 같은 키로 본다
    at: (usize, u8),
}

/// 누르는 중인 손가락 하나 (포인터는 sequence가 None)
struct Touch {
    sequence: Option<gdk::EventSequence>,
    began: (usize, u8),
    began_point: Option<graphene::Point>,
    /// 지금 손가락 아래에서 칠 키. 처음 키에서 벗어났으면 None (글자 키는 다른 글자 키로 옮겨 간다)
    over: Option<(usize, u8)>,
    /// 지우기 되풀이 또는 글자 키 길게 누르기 타이머
    repeat: Option<Rc<Cell<Option<glib::SourceId>>>>,
    /// 스페이스 막대 좌우 슬라이드 커서 이동 상태 (조합 중이 아닐 때만 활성)
    space_anchor_x: f32,
    space_sliding: bool,
    /// 아래로 쓸어 내리기 / 길게 누르기로 확정된 보조 기호
    secondary: Option<char>,
}

/// 셸 창 전용 상단 도구 막대 (잠금·로그인 화면의 Embedded에는 만들지 않는다)
struct Toolbar {
    container: gtk::Box,
    wing_btn: gtk::Button,
    tuner_btn: gtk::Button,
    size_btn: gtk::Button,
    mode_btn: gtk::Button,
    hanja_btn: gtk::Button,
    puck_mode_btn: gtk::Button,
    hand_btn: gtk::Button,
    drag_handle: gtk::Box,
    drag_pill: gtk::Box,
    quick_paste_btn: gtk::Button,
    quick_paste_text: gtk::Label,
    hide_btn: gtk::Button,
    resize_grip: gtk::Label,
}

/// Prototype B 外侧护掌缓冲区（Esc / Tab / Ctrl / ⌫，仅在 셸 窗口模式显示，锁屏严格隔离）
struct PalmGuard {
    left_col: gtk::Box,
    right_col: gtk::Box,
    left_buttons: [gtk::Button; 4],
    right_buttons: [gtk::Button; 4],
}

/// 셸 창 전용 하단 触屏摇杆控制条（Esc / Tab / Ctrl + NavPuck，锁屏严格隔离）
struct NavStrip {
    container: gtk::Box,
    keys_box: gtk::Box,
    esc_btn: gtk::Button,
    tab_btn: gtk::Button,
    ctrl_btn: gtk::Button,
    puck: NavPuck,
}

type DragCallbacks = (Rc<dyn Fn()>, Rc<dyn Fn(f64, f64)>, Rc<dyn Fn()>);
type ResizeCallbacks = (Rc<dyn Fn()>, Rc<dyn Fn(f64, f64)>, Rc<dyn Fn()>);

struct Inner {
    tr: Translations,
    sink: Rc<dyn KeySink>,
    board: RefCell<Board>,
    /// 키보드 전체 (Window면 띠와 판, Embedded면 판)
    root: gtk::Widget,
    /// 판 위의 투명한 띠 (Window)
    room: Option<gtk::Box>,
    revealer: gtk::Revealer,
    panel: gtk::Box,
    toolbar: Option<Toolbar>,
    palm_guard: Option<PalmGuard>,
    nav_strip: Option<NavStrip>,
    resize_grip: Option<gtk::Label>,
    grid: gtk::Grid,
    /// 단축 줄 (Window). 칸은 키 격자와 같은 46칸(분체 64칸, 悬浮紧凑 40칸)이다
    bar: Option<gtk::Grid>,
    /// 悬浮单手舱按需候选外罩（挂于 `host` 覆盖层，贴齐 `room` 底沿，候选显隐 0 px 位移）
    floating_bar_box: Option<gtk::Box>,
    /// 悬浮单手舱 Row-4 集成摇杆的格子范围 `(row, start_col, width)`，供 `slot_at` 排除非键区
    nav_puck_span: Cell<Option<(usize, u8, u8)>>,
    /// 단축 줄에 내놓는 명령
    commands: Cell<Commands>,
    /// 입력기의 후보 (Window)
    candidates: CandidateView,
    /// 입력기가 빈 문자열이 아닌 preedit 조합 중인지 (v3, 후보가 비어도 조합 보호)
    preedit_active: Cell<bool>,
    /// 컴포지터가 v3 preedit 보고를 지원하는지 (v1/v2 컴포지터에서는 false = fail-closed)
    preedit_supported: Cell<bool>,
    /// 미리 보기 풍선을 띄우는 겹치기와 풍선
    host: gtk::Overlay,
    preview: gtk::Label,
    placed: RefCell<Vec<Placed>>,
    touches: RefCell<Vec<Touch>>,
    globe: Cell<bool>,
    /// 단축 줄에 콘솔 키를 둔다 (xkb 자판일 때, fcitx.rs의 console_keys_of)
    console: Cell<bool>,
    /// 스페이스 막대에 옅게 보이는 지금 입력 소스 이름 (입력 소스가 둘 이상일 때, iPadOS). 병음과 ABC는 둘 다 QWERTY라
    /// 이것이 없으면 겉으로 같다
    space_label: RefCell<Option<String>>,
    shell_controls: Cell<bool>,
    target_width: Cell<i32>,
    quick_paste_ready: Cell<bool>,
    mode: Cell<OskMode>,
    scale: Cell<f64>,
    screen_height: Cell<i32>,
    row: Cell<i32>,
    row_override: Cell<Option<i32>>,
    palm_guard_px: Cell<i32>,
    hand: Cell<HandSide>,
    panel_opacity: Cell<Option<f64>>,
    opacity_provider: RefCell<Option<(gdk::Display, gtk::CssProvider)>>,
    mode_label_override: RefCell<Option<String>>,
    on_next_source: RefCell<Option<Rc<dyn Fn()>>>,
    on_hide: RefCell<Option<Rc<dyn Fn()>>>,
    on_concealed: RefCell<Option<Rc<dyn Fn()>>>,
    on_return: RefCell<Option<Rc<dyn Fn()>>>,
    on_mode_cycle: RefCell<Option<Rc<dyn Fn()>>>,
    on_size_cycle: RefCell<Option<Rc<dyn Fn()>>>,
    on_drag: RefCell<Option<DragCallbacks>>,
    on_resize: RefCell<Option<ResizeCallbacks>>,
    on_quick_paste: RefCell<Option<Rc<dyn Fn()>>>,
    on_expand_changed: RefCell<Option<Rc<dyn Fn(bool)>>>,
    on_wing_toggle: RefCell<Option<Rc<dyn Fn()>>>,
    on_tuner_toggle: RefCell<Option<Rc<dyn Fn()>>>,
    on_hand_swap: RefCell<Option<Rc<dyn Fn()>>>,
    on_scroll_axis: RefCell<Option<Rc<dyn Fn(i32, i32)>>>,
}

/// 화면 키보드 하나
#[derive(Clone)]
pub struct Keyboard(Rc<Inner>);

/// 키보드를 붙들지 않는 손잡이. 키보드가 붙든 처리기(지구본 등)가 다시 키보드를 부를 때 쓴다
#[derive(Clone)]
pub struct WeakKeyboard(std::rc::Weak<Inner>);

impl Inner {
    fn clear_opacity_provider(&self) {
        if let Some((display, provider)) = self.opacity_provider.borrow_mut().take() {
            gtk::style_context_remove_provider_for_display(&display, &provider);
        }
    }

    fn apply_opacity_css(&self, op: f64) {
        // 保持 panel 自身不透明度为 1.0，避免淡化按键文字与符号图标
        self.panel.set_opacity(1.0);
        let pct = (op * 100.0).round() as i32;
        let key_pct = (pct + 4).min(100);
        let css = format!(
            ".osk.osk-surface-alpha:not(.split) {{\n\
               background: color-mix(in srgb, var(--osk-bg) {pct}%, transparent);\n\
             }}\n\
             .osk.osk-surface-alpha .osk-key {{\n\
               background: color-mix(in srgb, var(--osk-key) {key_pct}%, transparent);\n\
             }}\n\
             .osk.osk-surface-alpha .osk-key.function {{\n\
               background: color-mix(in srgb, var(--osk-key-function) {key_pct}%, transparent);\n\
             }}\n\
             .osk.osk-surface-alpha .osk-key.function.on {{\n\
               background: color-mix(in srgb, var(--osk-key) {key_pct}%, transparent);\n\
             }}\n\
             .osk.osk-surface-alpha .osk-slot.pressed > .osk-key {{\n\
               background: color-mix(in srgb, var(--osk-key-function) {key_pct}%, transparent);\n\
             }}\n\
             .osk.osk-surface-alpha .osk-slot.pressed > .osk-key.function {{\n\
               background: color-mix(in srgb, var(--osk-key) {key_pct}%, transparent);\n\
             }}\n"
        );
        let target_display = self.panel.display();
        let mut slot = self.opacity_provider.borrow_mut();
        if let Some((existing_display, provider)) = slot.as_ref() {
            if *existing_display == target_display {
                provider.load_from_string(&css);
                return;
            }
        }
        if let Some((old_display, old_provider)) = slot.take() {
            gtk::style_context_remove_provider_for_display(&old_display, &old_provider);
        }
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&css);
        gtk::style_context_add_provider_for_display(
            &target_display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        *slot = Some((target_display, provider));
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.clear_opacity_provider();
    }
}

impl WeakKeyboard {
    pub fn upgrade(&self) -> Option<Keyboard> {
        self.0.upgrade().map(Keyboard)
    }
}

impl Keyboard {
    pub fn new(sink: Rc<dyn KeySink>, room: Room) -> Self {
        install_style();
        let tr = Translations::load(TRANSLATIONS);
        let is_window = matches!(room, Room::Window);
        let grid = gtk::Grid::builder()
            .column_homogeneous(true)
            .row_homogeneous(true)
            .hexpand(true)
            .build();
        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["osk"])
            .hexpand(true)
            .build();
        // 셸 창 전용 상단 도구 막대(기본 숨김, enable_shell_controls() 호출 시 표시). Embedded에는 두지 않는다
        let toolbar = is_window.then(|| {
            let wing_btn = gtk::Button::builder()
                .label("⚡")
                .css_classes(["osk-tool-btn", "osk-wing-btn"])
                .focusable(false)
                .tooltip_text("快捷面板（零位移外挂翼）")
                .build();
            wing_btn.update_property(&[gtk::accessible::Property::Label("快捷面板")]);

            let tuner_btn = gtk::Button::builder()
                .label("🎛")
                .css_classes(["osk-tool-btn", "osk-tuner-btn"])
                .focusable(false)
                .tooltip_text("形态与尺寸实时调节")
                .build();
            tuner_btn.update_property(&[gtk::accessible::Property::Label("键盘实时调节")]);

            let size_btn = gtk::Button::builder()
                .label("M")
                .css_classes(["osk-tool-btn"])
                .focusable(false)
                .tooltip_text(tr.get("keyboard-size"))
                .build();
            size_btn.update_property(&[gtk::accessible::Property::Label(&tr.get("keyboard-size"))]);

            let mode_btn = gtk::Button::builder()
                .label("▬")
                .css_classes(["osk-tool-btn"])
                .focusable(false)
                .tooltip_text(tr.get("keyboard-mode-docked"))
                .build();
            mode_btn.update_property(&[gtk::accessible::Property::Label(
                &tr.get("keyboard-mode-docked"),
            )]);

            let hanja_btn = gtk::Button::builder()
                .label("漢")
                .css_classes(["osk-tool-btn"])
                .focusable(false)
                .visible(false)
                .tooltip_text("한자")
                .build();
            hanja_btn.update_property(&[gtk::accessible::Property::Label("한자")]);

            let puck_mode_btn = gtk::Button::builder()
                .label("✥")
                .css_classes(["osk-tool-btn", "osk-nav-mode-btn"])
                .focusable(false)
                .visible(false)
                .tooltip_text("切换摇杆模式：光标 / 滚动")
                .build();
            puck_mode_btn.update_property(&[gtk::accessible::Property::Label("摇杆模式切换")]);

            let hand_btn = gtk::Button::builder()
                .label("⇄")
                .css_classes(["osk-tool-btn"])
                .focusable(false)
                .tooltip_text("切换左右单手镜像")
                .build();
            hand_btn.update_property(&[gtk::accessible::Property::Label("左右手镜像切换")]);

            let drag_pill = gtk::Box::builder()
                .css_classes(["osk-drag-pill"])
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .accessible_role(gtk::AccessibleRole::Presentation)
                .build();
            let drag_handle = gtk::Box::builder()
                .css_classes(["osk-drag-handle"])
                .hexpand(true)
                .halign(gtk::Align::Fill)
                .valign(gtk::Align::Fill)
                .focusable(false)
                .tooltip_text(tr.get("keyboard-drag"))
                .build();
            drag_handle.update_property(&[gtk::accessible::Property::Label(
                &tr.get("keyboard-drag"),
            )]);
            drag_handle.append(&drag_pill);

            let quick_paste_a11y = tr.get("keyboard-quick-paste");
            let quick_paste_text = gtk::Label::builder()
                .label("")
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(18)
                .single_line_mode(true)
                .accessible_role(gtk::AccessibleRole::Presentation)
                .build();
            let quick_paste_btn = gtk::Button::builder()
                .child(&quick_paste_text)
                .css_classes(["osk-quick-paste"])
                .focusable(false)
                .visible(false)
                .tooltip_text(&quick_paste_a11y)
                .build();
            // 접근성 이름에는 일반 문구만 넣고 내부 라벨은 Presentation으로 두어 클립보드 텍스트를 AT-SPI에 노출하지 않는다
            quick_paste_btn
                .update_property(&[gtk::accessible::Property::Label(&quick_paste_a11y)]);

            let hide_btn = gtk::Button::builder()
                .label("⌄")
                .css_classes(["osk-tool-btn"])
                .focusable(false)
                .tooltip_text(tr.get("keyboard-hide"))
                .build();
            hide_btn.update_property(&[gtk::accessible::Property::Label(&tr.get("keyboard-hide"))]);

            let resize_grip = gtk::Label::builder()
                .label("⤡")
                .css_classes(["osk-tool-btn", "osk-resize-grip"])
                .focusable(false)
                .visible(false)
                .tooltip_text(tr.get("keyboard-resize"))
                .build();
            resize_grip.update_property(&[gtk::accessible::Property::Label(
                &tr.get("keyboard-resize"),
            )]);

            let container = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(4)
                .css_classes(["osk-toolbar"])
                .hexpand(true)
                .visible(false)
                .build();
            container.set_size_request(-1, TOOLBAR_HEIGHT);
            container.append(&wing_btn);
            container.append(&tuner_btn);
            container.append(&mode_btn);
            container.append(&size_btn);
            container.append(&drag_handle);
            container.append(&quick_paste_btn);
            container.append(&hanja_btn);
            container.append(&puck_mode_btn);
            container.append(&hand_btn);
            container.append(&hide_btn);
            container.append(&resize_grip);
            panel.append(&container);

            Toolbar {
                container,
                wing_btn,
                tuner_btn,
                size_btn,
                mode_btn,
                hanja_btn,
                puck_mode_btn,
                hand_btn,
                drag_handle,
                drag_pill,
                quick_paste_btn,
                quick_paste_text,
                hide_btn,
                resize_grip,
            }
        });
        // 잠금·로그인 화면에는 단축 줄을 두지 않는다(모듈 설명)
        let bar = is_window.then(|| {
            let bar = gtk::Grid::builder()
                .column_homogeneous(true)
                .row_homogeneous(true)
                .hexpand(true)
                .build();
            panel.append(&bar);
            bar
        });
        // 후보를 펼치는 판은 글자판과 같은 자리에 겹친다. 글자판의 크기를 따르고 판의 높이는 그대로다
        let candidates = CandidateView::new();
        let keys = gtk::Overlay::builder().child(&grid).hexpand(true).build();
        keys.add_overlay(candidates.panel());
        let palm_guard = if is_window {
            let mk_col = || {
                let col = gtk::Box::builder()
                    .orientation(gtk::Orientation::Vertical)
                    .spacing(4)
                    .homogeneous(true)
                    .css_classes(["osk-palm-guard"])
                    .visible(false)
                    .build();
                let labels = ["Esc", "Tab", "Ctrl", "⌫"];
                let buttons: [gtk::Button; 4] = std::array::from_fn(|i| {
                    let btn = gtk::Button::builder()
                        .label(labels[i])
                        .css_classes(["osk-palm-key"])
                        .focusable(false)
                        .vexpand(true)
                        .build();
                    col.append(&btn);
                    btn
                });
                (col, buttons)
            };
            let (left_col, left_buttons) = mk_col();
            let (right_col, right_buttons) = mk_col();
            let body_row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(2)
                .hexpand(true)
                .build();
            body_row.append(&left_col);
            body_row.append(&keys);
            body_row.append(&right_col);
            panel.append(&body_row);
            Some(PalmGuard {
                left_col,
                right_col,
                left_buttons,
                right_buttons,
            })
        } else {
            panel.append(&keys);
            None
        };
        let nav_strip = is_window.then(|| {
            let esc_btn = gtk::Button::builder()
                .label("Esc")
                .css_classes(["osk-nav-key"])
                .focusable(false)
                .build();
            let tab_btn = gtk::Button::builder()
                .label("Tab")
                .css_classes(["osk-nav-key"])
                .focusable(false)
                .build();
            let ctrl_btn = gtk::Button::builder()
                .label("Ctrl")
                .css_classes(["osk-nav-key"])
                .focusable(false)
                .build();
            let keys_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(4)
                .hexpand(true)
                .valign(gtk::Align::Center)
                .build();
            keys_box.append(&esc_btn);
            keys_box.append(&tab_btn);
            keys_box.append(&ctrl_btn);
            let puck = NavPuck::new();
            let container = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(6)
                .css_classes(["osk-nav-strip"])
                .hexpand(true)
                .visible(false)
                .build();
            container.set_size_request(-1, NAV_STRIP_HEIGHT);
            container.append(&keys_box);
            container.append(puck.widget());
            panel.append(&container);
            NavStrip {
                container,
                keys_box,
                esc_btn,
                tab_btn,
                ctrl_btn,
                puck,
            }
        });

        let resize_grip: Option<gtk::Label> = toolbar.as_ref().map(|t| t.resize_grip.clone());

        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(SLIDE)
            .reveal_child(false)
            .valign(gtk::Align::End)
            .child(&panel)
            .build();
        let preview = gtk::Label::builder()
            .css_classes(["osk-preview"])
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .can_target(false)
            .visible(false)
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        let (root, room, host, floating_bar_box) = match room {
            Room::Window => {
                // 창은 크기가 그대로이고(띠와 판), 판은 창의 아래 끝에서 미끄러져 나온다
                revealer.set_vexpand(true);
                let room = gtk::Box::builder().can_target(false).build();
                let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
                column.append(&room);
                column.append(&revealer);
                let host = gtk::Overlay::builder().child(&column).build();
                let floating_bar = gtk::Box::builder()
                    .orientation(gtk::Orientation::Horizontal)
                    .css_classes(["osk-floating-candidates"])
                    .halign(gtk::Align::Fill)
                    .valign(gtk::Align::Start)
                    .visible(false)
                    .build();
                floating_bar.set_size_request(-1, BAR_HEIGHT);
                host.add_overlay(&floating_bar);
                host.add_overlay(&preview);
                (
                    host.clone().upcast::<gtk::Widget>(),
                    Some(room),
                    host,
                    Some(floating_bar),
                )
            }
            Room::Embedded(host) => {
                host.add_overlay(&preview);
                (revealer.clone().upcast::<gtk::Widget>(), None, host, None)
            }
        };
        root.update_property(&[gtk::accessible::Property::Label(&tr.get("keyboard-title"))]);
        let keyboard = Self(Rc::new(Inner {
            tr,
            sink,
            board: RefCell::default(),
            root,
            room,
            revealer,
            panel,
            toolbar,
            palm_guard,
            nav_strip,
            resize_grip,
            grid,
            bar,
            floating_bar_box,
            nav_puck_span: Cell::new(None),
            commands: Cell::default(),
            candidates,
            preedit_active: Cell::new(false),
            preedit_supported: Cell::new(false),
            host,
            preview,
            placed: RefCell::default(),
            touches: RefCell::default(),
            globe: Cell::new(false),
            console: Cell::new(true),
            space_label: RefCell::default(),
            shell_controls: Cell::new(false),
            target_width: Cell::new(0),
            quick_paste_ready: Cell::new(false),
            mode: Cell::new(OskMode::Docked),
            scale: Cell::new(SCALE_MEDIUM),
            screen_height: Cell::new(0),
            row: Cell::new(MIN_ROW),
            row_override: Cell::new(None),
            palm_guard_px: Cell::new(0),
            hand: Cell::new(HandSide::Right),
            panel_opacity: Cell::new(None),
            opacity_provider: RefCell::new(None),
            mode_label_override: RefCell::new(None),
            on_next_source: RefCell::default(),
            on_hide: RefCell::default(),
            on_concealed: RefCell::default(),
            on_return: RefCell::default(),
            on_mode_cycle: RefCell::default(),
            on_size_cycle: RefCell::default(),
            on_drag: RefCell::default(),
            on_resize: RefCell::default(),
            on_quick_paste: RefCell::default(),
            on_expand_changed: RefCell::default(),
            on_wing_toggle: RefCell::default(),
            on_tuner_toggle: RefCell::default(),
            on_hand_swap: RefCell::default(),
            on_scroll_axis: RefCell::default(),
        }));
        keyboard.listen();
        if keyboard.0.room.is_some() {
            keyboard.0.panel.add_css_class("osk-surface-alpha");
            let weak_realize = Rc::downgrade(&keyboard.0);
            keyboard.0.panel.connect_realize(move |_| {
                if let Some(inner) = weak_realize.upgrade()
                    && let Some(op) = inner.panel_opacity.get()
                {
                    inner.apply_opacity_css(op);
                }
            });
            let weak_unr = Rc::downgrade(&keyboard.0);
            keyboard.0.panel.connect_unrealize(move |_| {
                if let Some(inner) = weak_unr.upgrade() {
                    inner.clear_opacity_provider();
                }
            });
        }
        keyboard.0.rebuild();
        keyboard.0.resize();
        keyboard
    }

    /// 창에 넣을 위젯
    pub fn widget(&self) -> &gtk::Widget {
        &self.0.root
    }

    pub fn downgrade(&self) -> WeakKeyboard {
        WeakKeyboard(Rc::downgrade(&self.0))
    }

    /// 셸 창 전용 상단 도구 막대(크기/모드/드래그/숨기기)와 플로팅 크기 조절 손잡이, 触屏摇杆控制条를 켠다.
    /// 잠금·로그인 화면(Embedded)에서는 아무 일도 하지 않는다
    pub fn enable_shell_controls(&self) {
        if self.0.toolbar.is_none() || self.0.shell_controls.replace(true) {
            return;
        }
        if let Some(toolbar) = &self.0.toolbar {
            toolbar.container.set_visible(true);
        }
        if let Some(nav) = &self.0.nav_strip {
            nav.container.set_visible(true);
        }
        self.0.sync_mode_chrome();
        self.0.sync_palm_guard();
        self.0.sync_hand_layout();
        self.0.resize();
    }

    /// 覆盖行高（物理校准后的逻辑像素 `24..=120 px`，传入 `None` 恢复屏幕比例计算）。Embedded 忽略
    pub fn set_row_height_override(&self, px: Option<i32>) {
        if self.0.room.is_none() {
            return;
        }
        let clean = px.map(|h| h.clamp(24, 120));
        if self.0.row_override.replace(clean) != clean {
            let row = self.0.effective_row_height();
            if self.0.row.replace(row) != row {
                self.0.resize();
                self.0.rebuild();
            }
            self.0.candidates.reflow_sheet();
        }
    }

    /// 设置 Prototype B 外侧护掌缓冲区宽度（0–160 px，0 为关闭）。Embedded 忽略
    pub fn set_palm_guard_px(&self, px: i32) {
        if self.0.palm_guard.is_none() {
            return;
        }
        let clamped = px.clamp(0, 160);
        if self.0.palm_guard_px.replace(clamped) != clamped {
            self.0.sync_palm_guard();
            if self.0.mode.get() == OskMode::Floating && self.0.target_width.get() > 0 {
                self.0.rebuild();
            }
        }
    }

    /// 设置单手贴边侧（控制护掌列与下沿/Row-4 摇杆的左右镜像）。Embedded 忽略
    pub fn set_hand_side(&self, hand: HandSide) {
        if self.0.room.is_none() {
            return;
        }
        if self.0.hand.replace(hand) != hand {
            self.0.sync_palm_guard();
            self.0.sync_hand_layout();
            if self.0.mode.get() == OskMode::Floating {
                self.0.rebuild();
            }
        }
    }

    /// 设置触屏摇杆最高巡航频率（8–26 Hz）
    pub fn set_joystick_max_hz(&self, max_hz: f32) {
        if let Some(nav) = &self.0.nav_strip {
            nav.puck.set_max_hz(max_hz);
        }
    }

    /// 设置主面板背景不透明度（0.55–0.98），通过 CSS `color-mix` 仅调节底板/键帽表面透明度，保持文字与图标 100% 锐利
    pub fn set_panel_opacity(&self, opacity: f64) {
        if self.0.room.is_none() {
            return;
        }
        let op = if opacity.is_finite() {
            opacity.clamp(0.55, 0.98)
        } else {
            0.94
        };
        self.0.panel_opacity.set(Some(op));
        self.0.apply_opacity_css(op);
    }

    /// 同步工具栏 ⚡ 快捷翼按钮激活态
    pub fn set_wing_active(&self, active: bool) {
        if let Some(toolbar) = &self.0.toolbar {
            if active {
                toolbar.wing_btn.add_css_class("active");
            } else {
                toolbar.wing_btn.remove_css_class("active");
            }
        }
    }

    /// 同步工具栏 🎛 实时调节面板按钮激活态
    pub fn set_tuner_active(&self, active: bool) {
        if let Some(toolbar) = &self.0.toolbar {
            if active {
                toolbar.tuner_btn.add_css_class("active");
            } else {
                toolbar.tuner_btn.remove_css_class("active");
            }
        }
    }

    /// 更新模式按钮短标签（如 B·护掌 / A·单手 / C·双手 / 经典底栏），持久覆盖默认图标
    pub fn set_mode_label(&self, label: &str) {
        if self.0.room.is_none() {
            return;
        }
        self.0.mode_label_override.replace(Some(label.to_owned()));
        if let Some(toolbar) = &self.0.toolbar {
            toolbar.mode_btn.set_label(label);
        }
    }

    pub fn connect_wing_toggle(&self, f: impl Fn() + 'static) {
        self.0.on_wing_toggle.replace(Some(Rc::new(f)));
    }

    pub fn connect_tuner_toggle(&self, f: impl Fn() + 'static) {
        self.0.on_tuner_toggle.replace(Some(Rc::new(f)));
    }

    pub fn connect_hand_swap(&self, f: impl Fn() + 'static) {
        self.0.on_hand_swap.replace(Some(Rc::new(f)));
    }

    pub fn connect_scroll_axis(&self, f: impl Fn(i32, i32) + 'static) {
        self.0.on_scroll_axis.replace(Some(Rc::new(f)));
    }

    /// 표시 형태(Docked/Floating/Split)를 바꾼다. 잠금·로그인 화면(Embedded)에서는 항상 Docked를 유지한다
    pub fn set_mode(&self, mode: OskMode) {
        if self.0.room.is_none() {
            return;
        }
        let changed = self.0.mode.replace(mode) != mode;
        self.0.sync_mode_chrome();
        if changed {
            self.0.cancel_all();
            self.0.rebuild();
            self.0.resize();
            self.0.candidates.reflow_sheet();
        }
    }

    pub fn mode(&self) -> OskMode {
        self.0.mode.get()
    }

    /// 스케일(0.75x–1.35x)을 바꾼다
    pub fn set_scale(&self, scale: f64) {
        let scale = clamp_scale(scale);
        let changed = (self.0.scale.get() - scale).abs() > 1e-4;
        self.0.scale.set(scale);
        if let Some(toolbar) = &self.0.toolbar {
            toolbar.size_btn.set_label(scale_preset_label(scale));
            let pct = (scale * 100.0).round() as i32;
            toolbar
                .size_btn
                .set_tooltip_text(Some(&format!("{} ({pct}%)", self.0.tr.get("keyboard-size"))));
        }
        if changed {
            let row = self.0.effective_row_height();
            if self.0.row.replace(row) != row {
                self.0.resize();
                self.0.rebuild();
            }
            self.0.candidates.reflow_sheet();
        }
    }

    pub fn scale(&self) -> f64 {
        self.0.scale.get()
    }

    /// 분체(Split) 모드일 때 가운데 투명 틈의 (시작 비율, 끝 비율)을 돌려준다 (0.0..=1.0).
    /// 셸은 이 구간을 Wayland 입력 영역에서 빼서 터치·클릭이 아래 앱으로 바로 통과하게 한다
    pub fn split_gap_ratios(&self) -> Option<(f64, f64)> {
        (self.0.mode.get() == OskMode::Split).then(|| {
            let total = f64::from(layout::SPLIT_COLUMNS);
            (
                f64::from(layout::SPLIT_LEFT_COLUMNS) / total,
                f64::from(layout::SPLIT_LEFT_COLUMNS + layout::SPLIT_GAP_COLUMNS) / total,
            )
        })
    }

    pub fn connect_mode_cycle(&self, f: impl Fn() + 'static) {
        self.0.on_mode_cycle.replace(Some(Rc::new(f)));
    }

    pub fn connect_size_cycle(&self, f: impl Fn() + 'static) {
        self.0.on_size_cycle.replace(Some(Rc::new(f)));
    }

    pub fn connect_drag(
        &self,
        on_begin: impl Fn() + 'static,
        on_offset: impl Fn(f64, f64) + 'static,
        on_end: impl Fn() + 'static,
    ) {
        self.0
            .on_drag
            .replace(Some((Rc::new(on_begin), Rc::new(on_offset), Rc::new(on_end))));
    }

    pub fn connect_resize(
        &self,
        on_begin: impl Fn() + 'static,
        on_offset: impl Fn(f64, f64) + 'static,
        on_end: impl Fn() + 'static,
    ) {
        self.0
            .on_resize
            .replace(Some((Rc::new(on_begin), Rc::new(on_offset), Rc::new(on_end))));
    }

    /// 화면 높이(논리 픽셀)에 맞춰 키 높이를 정한다
    pub fn set_screen_height(&self, height: i32) {
        self.0.screen_height.set(height);
        let row = self.0.effective_row_height();
        if self.0.row.replace(row) != row {
            self.0.resize();
            self.0.rebuild();
        }
        self.0.candidates.reflow_sheet();
    }

    /// 창 크기 조절·회전 후 펼쳐진 후보 판의 열 폭을 재계산한다
    pub fn reflow_candidates(&self) {
        self.0.candidates.reflow_sheet();
    }

    /// 입력기 후보 펼침 판이 현재 열려 있는지
    pub fn is_candidates_expanded(&self) -> bool {
        self.0.candidates.is_expanded()
    }

    /// 후보 펼침 판이 열리거나 닫힐 때 알린다 (분체 모드 입력 영역 갱신용)
    pub fn connect_expand_changed(&self, f: impl Fn(bool) + 'static) {
        self.0.on_expand_changed.replace(Some(Rc::new(f)));
    }

    /// 입력기 preedit 조합 활성 여부를 반영한다 (후보가 비어 있어도 조합 중이면 슬라이드·보조 기호를 차단)
    pub fn set_preedit_active(&self, active: bool) {
        let prev = self.0.preedit_active.replace(active);
        if active && !prev {
            self.0.cancel_composition_incompatible_gestures();
        }
    }

    /// (띠의 높이, 판의 높이). 셸은 판의 자리만 창의 입력 영역으로 둔다. 컴포지터는 그 위쪽 끝까지 창 자리를 줄인다
    /// (comp/src/osk.rs의 keyboard_top). 단축 줄은 판 안이므로 창이 단축 줄을 가리지 않는다
    pub fn heights(&self) -> (i32, i32) {
        let row = self.0.row.get();
        if self.0.room.is_some() {
            let extra_top = if self.0.shell_controls.get() {
                TOOLBAR_HEIGHT
            } else {
                0
            };
            if self.0.mode.get() == OskMode::Floating {
                // 悬浮单手舱：顶部 room 至少 48px 承载按需候选条；底部无常驻 nav_strip（节省 96px）
                return (
                    preview_room_floating(row, extra_top),
                    panel_height(row) + extra_top,
                );
            }
            let extra_bottom = if self.0.shell_controls.get() {
                NAV_STRIP_HEIGHT
            } else {
                0
            };
            (
                preview_room_with_extra(row, extra_top),
                panel_with_bar_height(row) + extra_top + extra_bottom,
            )
        } else {
            (0, panel_height(row))
        }
    }

    /// 입력 소스가 바뀌었다 (한글이면 두벌식, 그 밖은 QWERTY)
    pub fn set_script(&self, script: Script) {
        if self.0.board.borrow_mut().set_script(script) {
            self.0.rebuild();
            self.0.sync_hanja_btn();
        }
    }

    /// 단축 줄에 내놓을 명령 (컴포지터가 글 칸마다 알린다)
    pub fn set_commands(&self, commands: Commands) {
        if self.0.commands.replace(commands) != commands {
            self.0.rebuild();
        }
    }

    /// 입력기의 후보가 바뀌었다. 단축 줄이 없는 키보드(잠금·로그인 화면)에는 보이지 않는다
    pub fn set_candidates(&self, candidates: Candidates) {
        let inner = &self.0;
        if inner.bar.is_none() {
            return;
        }
        let had = !inner.candidates.is_empty();
        inner.candidates.update(candidates);
        let has = !inner.candidates.is_empty();
        if has && !inner.touches.borrow().is_empty() {
            // 조합 후보가 뜨면 스페이스 슬라이드·길게 누르기 타이머만 정리하고 일반 글자 키 누르기는 유지한다
            inner.cancel_composition_incompatible_gestures();
        }
        if !has {
            inner.expand(false);
        }
        if had != has {
            inner.refresh_bar();
        }
    }

    /// 셸 도구 막대의 비암호 빠른 붙여넣기 칩을 갱신하거나 숨긴다 (Embedded에서는 무시)
    pub fn set_quick_paste(&self, preview: Option<&str>) {
        let Some(toolbar) = &self.0.toolbar else {
            return;
        };
        if !self.0.shell_controls.get() {
            self.0.quick_paste_ready.set(false);
            toolbar.quick_paste_text.set_label("");
            toolbar.quick_paste_btn.set_visible(false);
            return;
        }
        match preview.filter(|text| !text.is_empty()) {
            Some(text) => {
                self.0.quick_paste_ready.set(true);
                toolbar.quick_paste_text.set_label(text);
            }
            None => {
                self.0.quick_paste_ready.set(false);
                toolbar.quick_paste_text.set_label("");
            }
        }
        self.0.sync_floating_toolbar_budget();
    }

    /// 通知键盘当前宿主分配的目标逻辑宽度（用于悬浮工具栏窄宽响应式裁剪，确保收起/缩放手柄永不溢出）
    pub fn set_target_width(&self, width: i32) {
        let clean = width.max(0);
        if self.0.target_width.replace(clean) != clean {
            self.0.sync_floating_toolbar_budget();
            if self.0.mode.get() == OskMode::Floating {
                self.0.rebuild();
            }
        }
    }

    /// 빠른 붙여넣기 칩을 눌렀다
    pub fn connect_quick_paste(&self, f: impl Fn() + 'static) {
        self.0.on_quick_paste.replace(Some(Rc::new(f)));
    }

    /// 입력 칸 전환 등으로 진행 중인 터치 제스처(스페이스 슬라이드·길게 누르기)를 안전하게 초기화한다
    pub fn reset_gestures(&self) {
        self.0.cancel_all();
    }

    /// 후보를 골랐다: (후보들의 번호, 차례)
    pub fn connect_candidate(&self, f: impl Fn(u32, u32) + 'static) {
        self.0.candidates.connect_select(f);
    }

    /// 단축 줄에 콘솔 키(esc, tab, ctrl, 방향키)를 둘지 (xkb 자판일 때만). 없애면 켜 둔 ctrl도 끈다
    pub fn set_console_keys(&self, console: bool) {
        if self.0.console.replace(console) != console {
            if !console {
                self.0.board.borrow_mut().drop_ctrl();
            }
            self.0.rebuild();
        }
    }

    /// 지금 입력 소스(fcitx5의 입력기 이름)를 따른다: 글자 배열(fcitx.rs의 script_of), 단축 줄의 콘솔 키
    /// (console_keys_of), 후보의 글자 모양(candidate_language), 입력 소스가 둘 이상(`several`)이면 지구본 키와 스페이스 막대의 이름. 이름은 잘 아는 입력
    /// 소스면 이 키보드의 문구(keyboard-source-*), 아니면 `name`(fcitx5가 주는 이름)이다. 바뀐 것이 있을 때 한 번 다시 만든다
    pub fn set_input_source(&self, input_method: &str, name: Option<&str>, several: bool) {
        let label = several
            .then(|| {
                self.source_name(input_method)
                    .or_else(|| name.map(str::to_owned))
            })
            .flatten()
            .filter(|label| !label.is_empty());
        let mut changed = self
            .0
            .board
            .borrow_mut()
            .set_script(script_of(input_method));
        let console = console_keys_of(input_method);
        if self.0.console.replace(console) != console {
            if !console {
                self.0.board.borrow_mut().drop_ctrl();
            }
            changed = true;
        }
        changed |= self.0.globe.replace(several) != several;
        changed |= self.0.space_label.replace(label.clone()) != label;
        self.0
            .candidates
            .set_language(candidate_language(input_method));
        if changed {
            self.0.rebuild();
            self.0.sync_hanja_btn();
        }
    }

    /// 잘 아는 입력 소스의 이름 (메뉴 막대의 입력 메뉴와 같은 이름). 모르면 None
    fn source_name(&self, input_method: &str) -> Option<String> {
        let id = match input_method {
            "keyboard-us" => "keyboard-source-abc",
            "hangul" => "keyboard-source-hangul",
            "pinyin" => "keyboard-source-pinyin",
            _ => return None,
        };
        Some(self.0.tr.get(id))
    }

    /// 입력 소스를 바꾸는 지구본 키를 둘지 (입력 소스가 둘 이상일 때)
    pub fn set_globe(&self, globe: bool) {
        if self.0.globe.replace(globe) != globe {
            self.0.rebuild();
        }
    }

    /// 컴포지터가 v4 스크롤 축을 지원하는지 알린다. 미지원이면 摇杆 모드를 커서 전용으로 제한한다
    pub fn set_scroll_supported(&self, supported: bool) {
        if let Some(nav) = &self.0.nav_strip {
            nav.puck.set_scroll_supported(supported);
        }
        self.0.sync_puck_mode_btn();
    }

    /// 배경화면 위(잠금·로그인 화면)에서는 어두운 모양을 쓴다. 셸의 창은 창의 dark 클래스를 따른다
    pub fn set_dark(&self, dark: bool) {
        for widget in [&self.0.root, self.0.preview.upcast_ref()] {
            if dark {
                widget.add_css_class("dark");
            } else {
                widget.remove_css_class("dark");
            }
        }
    }

    /// 지구본 키를 눌렀다
    pub fn connect_next_source(&self, f: impl Fn() + 'static) {
        self.0.on_next_source.replace(Some(Rc::new(f)));
    }

    /// Enter를 보냈다 (글을 냈다)
    pub fn connect_return(&self, f: impl Fn() + 'static) {
        self.0.on_return.replace(Some(Rc::new(f)));
    }

    /// 키보드 가리기 키를 눌렀다
    pub fn connect_hide(&self, f: impl Fn() + 'static) {
        self.0.on_hide.replace(Some(Rc::new(f)));
    }

    /// 다 들어갔다 (conceal 뒤)
    pub fn connect_concealed(&self, f: impl Fn() + 'static) {
        self.0.on_concealed.replace(Some(Rc::new(f)));
    }

    /// 나오기 시작하면 참, 다 들어가면 거짓을 알린다. 잠금·로그인 화면이 그동안 내용의 여백을 줄인다(embed.rs)
    pub fn connect_reveal_changed(&self, f: impl Fn(bool) + 'static) {
        let f = Rc::new(f);
        let shown = f.clone();
        self.0
            .revealer
            .connect_reveal_child_notify(move |revealer| {
                if revealer.reveals_child() {
                    shown(true);
                }
            });
        self.0
            .revealer
            .connect_child_revealed_notify(move |revealer| {
                if !revealer.is_child_revealed() && !revealer.reveals_child() {
                    f(false);
                }
            });
    }

    /// 미끄러져 나온다. 숨어 있다 나오면 글자 쪽, Shift 끔으로 시작한다(iPadOS)
    pub fn reveal(&self) {
        if !self.0.revealer.reveals_child() && self.0.board.borrow_mut().reset() {
            self.0.rebuild();
        }
        self.0.revealer.set_reveal_child(true);
    }

    /// 미끄러져 들어간다. 누르던 키는 그만둔다
    pub fn conceal(&self) {
        self.0.cancel_all();
        self.set_candidates(Candidates::default());
        self.0.revealer.set_reveal_child(false);
    }

    /// 나와 있거나 나오는 중이다
    pub fn is_revealed(&self) -> bool {
        self.0.revealer.reveals_child()
    }

    /// 후보 펼침 판(글자판 위 오버레이)이 패널 안에서 시작하는 y 오프셋
    pub fn candidate_sheet_top(&self) -> i32 {
        let toolbar_h = self
            .0
            .toolbar
            .as_ref()
            .map_or(0, |t| t.container.height().max(0));
        if self.0.mode.get() == OskMode::Floating {
            return toolbar_h;
        }
        let bar_h = self.0.bar.as_ref().map_or(0, |b| b.height().max(0));
        toolbar_h + bar_h
    }

    /// 컴포지터가 v3 preedit 이벤트를 지원하는지 설정한다 (미지원 시 조합 민감 제스처 fail-closed 차단)
    pub fn set_preedit_supported(&self, supported: bool) {
        self.0.preedit_supported.set(supported);
        if !supported {
            self.0.cancel_composition_incompatible_gestures();
        }
    }

    fn listen(&self) {
        self.listen_to_presses(self.0.grid.upcast_ref());
        if let Some(bar) = &self.0.bar {
            self.listen_to_presses(bar.upcast_ref());
        }
        if let Some(palm) = &self.0.palm_guard {
            for buttons in [&palm.left_buttons, &palm.right_buttons] {
                let actions = [
                    Action::Key(Special::Escape),
                    Action::Key(Special::Tab),
                    Action::Ctrl,
                    Action::Delete,
                ];
                for (btn, action) in buttons.iter().zip(actions) {
                    let weak = Rc::downgrade(&self.0);
                    btn.connect_clicked(move |_| {
                        if let Some(inner) = weak.upgrade() {
                            inner.apply(action);
                        }
                    });
                }
            }
        }
        if let Some(nav) = &self.0.nav_strip {
            let weak = Rc::downgrade(&self.0);
            nav.esc_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.apply(Action::Key(Special::Escape));
                }
            });
            let weak = Rc::downgrade(&self.0);
            nav.tab_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.apply(Action::Key(Special::Tab));
                }
            });
            let weak = Rc::downgrade(&self.0);
            nav.ctrl_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.apply(Action::Ctrl);
                }
            });
            let weak = Rc::downgrade(&self.0);
            nav.puck.connect_step(move |dir| {
                if let Some(inner) = weak.upgrade() {
                    inner.sink.send(Output::Key(dir.to_special()));
                }
            });
            let weak = Rc::downgrade(&self.0);
            nav.puck.connect_scroll(move |dx, dy| {
                if let Some(inner) = weak.upgrade() {
                    let cb = inner.on_scroll_axis.borrow().clone();
                    if let Some(cb) = cb {
                        cb(dx, dy);
                    }
                }
            });
            let weak = Rc::downgrade(&self.0);
            nav.puck.connect_mode_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.sync_puck_mode_btn();
                }
            });
        }
        if let Some(toolbar) = &self.0.toolbar {
            let weak = Rc::downgrade(&self.0);
            toolbar.hanja_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.sink.send(Output::Key(layout::Special::Hanja));
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.puck_mode_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade()
                    && let Some(nav) = &inner.nav_strip
                {
                    nav.puck.toggle_mode();
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.wing_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    call(&inner.on_wing_toggle);
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.tuner_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    call(&inner.on_tuner_toggle);
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.hand_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    call(&inner.on_hand_swap);
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.size_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    call(&inner.on_size_cycle);
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.mode_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    call(&inner.on_mode_cycle);
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.quick_paste_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    call(&inner.on_quick_paste);
                }
            });
            let weak = Rc::downgrade(&self.0);
            toolbar.hide_btn.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    call(&inner.on_hide);
                }
            });

            let drag = gtk::GestureDrag::new();
            // 플로팅 드래그 중 키보드 위젯이 고정된 전체화면 레이어 창 안에서 이동하므로,
            // 고정된 최상위 창(root) 좌표계의 누적 변위로 변환해 1:1 추적을 보장한다
            let drag_start_local = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
            let drag_start_root = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
            let weak_begin = Rc::downgrade(&self.0);
            let dsl_begin = drag_start_local.clone();
            let dsr_begin = drag_start_root.clone();
            drag.connect_drag_begin(move |gesture, x, y| {
                if let Some(inner) = weak_begin.upgrade()
                    && inner.mode.get() == OskMode::Floating
                {
                    dsl_begin.set((x, y));
                    let root_pt = gesture
                        .widget()
                        .and_then(|w| {
                            let root = w.root()?;
                            w.compute_point(&root, &graphene::Point::new(x as f32, y as f32))
                        })
                        .map(|p| (f64::from(p.x()), f64::from(p.y())))
                        .unwrap_or((x, y));
                    dsr_begin.set(root_pt);
                    let cb = inner.on_drag.borrow().as_ref().map(|(b, _, _)| b.clone());
                    if let Some(on_begin) = cb {
                        on_begin();
                    }
                }
            });
            let weak = Rc::downgrade(&self.0);
            let dsl_upd = drag_start_local.clone();
            let dsr_upd = drag_start_root.clone();
            drag.connect_drag_update(move |gesture, dx, dy| {
                if let Some(inner) = weak.upgrade()
                    && inner.mode.get() == OskMode::Floating
                {
                    let (sx, sy) = dsl_upd.get();
                    let (rx0, ry0) = dsr_upd.get();
                    let (root_dx, root_dy) = gesture
                        .widget()
                        .and_then(|w| {
                            let root = w.root()?;
                            w.compute_point(
                                &root,
                                &graphene::Point::new((sx + dx) as f32, (sy + dy) as f32),
                            )
                        })
                        .map(|p| (f64::from(p.x()) - rx0, f64::from(p.y()) - ry0))
                        .unwrap_or((dx, dy));
                    let cb = inner.on_drag.borrow().as_ref().map(|(_, u, _)| u.clone());
                    if let Some(on_offset) = cb {
                        on_offset(root_dx, root_dy);
                    }
                }
            });
            let weak = Rc::downgrade(&self.0);
            drag.connect_drag_end(move |_, _, _| {
                if let Some(inner) = weak.upgrade()
                    && inner.mode.get() == OskMode::Floating
                {
                    let cb = inner.on_drag.borrow().as_ref().map(|(_, _, e)| e.clone());
                    if let Some(on_end) = cb {
                        on_end();
                    }
                }
            });
            toolbar.drag_handle.add_controller(drag);
        }
        if let Some(grip) = &self.0.resize_grip {
            let resize = gtk::GestureDrag::new();
            // 크기 조절 중 우하단 손잡이 위젯이 이동하므로, 고정된 좌상단 기준(host 좌표계)의 누적 변위로 변환한다
            let start_local = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
            let start_host = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
            let weak_begin = Rc::downgrade(&self.0);
            let sl_begin = start_local.clone();
            let sh_begin = start_host.clone();
            resize.connect_drag_begin(move |gesture, x, y| {
                if let Some(inner) = weak_begin.upgrade()
                    && inner.mode.get() == OskMode::Floating
                {
                    sl_begin.set((x, y));
                    let host_pt = gesture
                        .widget()
                        .and_then(|w| {
                            w.compute_point(&inner.host, &graphene::Point::new(x as f32, y as f32))
                        })
                        .map(|p| (f64::from(p.x()), f64::from(p.y())))
                        .unwrap_or((x, y));
                    sh_begin.set(host_pt);
                    let cb = inner.on_resize.borrow().as_ref().map(|(b, _, _)| b.clone());
                    if let Some(on_begin) = cb {
                        on_begin();
                    }
                }
            });
            let weak = Rc::downgrade(&self.0);
            let sl_upd = start_local.clone();
            let sh_upd = start_host.clone();
            resize.connect_drag_update(move |gesture, dx, dy| {
                if let Some(inner) = weak.upgrade()
                    && inner.mode.get() == OskMode::Floating
                {
                    let (sx, sy) = sl_upd.get();
                    let (hx0, hy0) = sh_upd.get();
                    let (host_dx, host_dy) = gesture
                        .widget()
                        .and_then(|w| {
                            w.compute_point(
                                &inner.host,
                                &graphene::Point::new((sx + dx) as f32, (sy + dy) as f32),
                            )
                        })
                        .map(|p| (f64::from(p.x()) - hx0, f64::from(p.y()) - hy0))
                        .unwrap_or((dx, dy));
                    let cb = inner.on_resize.borrow().as_ref().map(|(_, u, _)| u.clone());
                    if let Some(on_offset) = cb {
                        on_offset(host_dx, host_dy);
                    }
                }
            });
            let weak = Rc::downgrade(&self.0);
            resize.connect_drag_end(move |_, _, _| {
                if let Some(inner) = weak.upgrade()
                    && inner.mode.get() == OskMode::Floating
                {
                    let cb = inner.on_resize.borrow().as_ref().map(|(_, _, e)| e.clone());
                    if let Some(on_end) = cb {
                        on_end();
                    }
                }
            });
            grip.add_controller(resize);
        }
        let weak = Rc::downgrade(&self.0);
        self.0
            .revealer
            .connect_child_revealed_notify(move |revealer| {
                if revealer.is_child_revealed() || revealer.reveals_child() {
                    return;
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let concealed = inner.on_concealed.borrow().clone();
                if let Some(concealed) = concealed {
                    concealed();
                }
            });
    }

    /// 격자(키 격자, 단축 줄)가 받은 누르기를 손가락마다 따라간다
    fn listen_to_presses(&self, grid: &gtk::Widget) {
        let controller = gtk::EventControllerLegacy::new();
        let weak = Rc::downgrade(&self.0);
        controller.connect_event(move |_, event| match weak.upgrade() {
            Some(inner) => inner.on_event(event),
            None => glib::Propagation::Proceed,
        });
        grid.add_controller(controller);
    }
}

/// 누르기의 단계
enum Phase {
    Begin,
    Move,
    End,
    Cancel,
}

impl Inner {
    /// 격자가 받은 손가락·포인터 이벤트. 키에 쓴 이벤트는 멈춘다
    fn on_event(self: &Rc<Self>, event: &gdk::Event) -> glib::Propagation {
        use gdk::EventType;
        let kind = event.event_type();
        let (sequence, phase) = match kind {
            EventType::TouchBegin => (Some(event.event_sequence()), Phase::Begin),
            EventType::TouchUpdate => (Some(event.event_sequence()), Phase::Move),
            EventType::TouchEnd => (Some(event.event_sequence()), Phase::End),
            EventType::TouchCancel => (Some(event.event_sequence()), Phase::Cancel),
            EventType::ButtonPress | EventType::ButtonRelease => {
                let primary = event
                    .downcast_ref::<gdk::ButtonEvent>()
                    .is_some_and(|button| button.button() == gdk::BUTTON_PRIMARY);
                // 터치를 흉내 낸 포인터 이벤트는 터치로 이미 받았다
                if !primary || event.is_pointer_emulated() {
                    return glib::Propagation::Proceed;
                }
                let phase = if kind == EventType::ButtonPress {
                    Phase::Begin
                } else {
                    Phase::End
                };
                (None, phase)
            }
            EventType::MotionNotify => {
                let pressing = self.touches.borrow().iter().any(|t| t.sequence.is_none());
                if !pressing || event.is_pointer_emulated() {
                    return glib::Propagation::Proceed;
                }
                (None, Phase::Move)
            }
            // 다른 곳이 누르기를 가져갔다. 누르던 키(지우기 되풀이)를 모두 그만둔다
            EventType::GrabBroken => {
                self.cancel_all();
                return glib::Propagation::Proceed;
            }
            _ => return glib::Propagation::Proceed,
        };
        let point = grid_point(&self.grid, event);
        let bar_point = self.bar.as_ref().and_then(|bar| grid_point(bar, event));
        let handled = match phase {
            Phase::Begin => self.begin_with_bar(sequence, point, bar_point),
            Phase::Move => {
                if !self.touches.borrow().iter().any(|t| t.sequence == sequence) {
                    false
                } else {
                    self.moved_with_bar(&sequence, point, bar_point);
                    true
                }
            }
            Phase::End => {
                if !self.touches.borrow().iter().any(|t| t.sequence == sequence) {
                    false
                } else {
                    self.end_with_bar(&sequence, point, bar_point);
                    true
                }
            }
            Phase::Cancel => {
                if !self.touches.borrow().iter().any(|t| t.sequence == sequence) {
                    false
                } else {
                    self.cancel(&sequence);
                    true
                }
            }
        };
        if handled {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    }

    #[cfg(test)]
    fn begin(
        self: &Rc<Self>,
        sequence: Option<gdk::EventSequence>,
        point: Option<graphene::Point>,
    ) {
        self.begin_with_bar(sequence, point, None);
    }

    fn begin_with_bar(
        self: &Rc<Self>,
        sequence: Option<gdk::EventSequence>,
        point: Option<graphene::Point>,
        bar_point: Option<graphene::Point>,
    ) -> bool {
        // 같은 손가락의 앞 누르기가 남았으면(끝을 놓쳤다) 버린다
        self.cancel(&sequence);
        // 단축 줄이 있으면 단축 줄 자체 좌표로 먼저 판정해 护掌 열로 인한 X 오프셋을 피한다
        let on_bar = self.bar.is_some()
            && (bar_point.is_some_and(|p| {
                let bw = self.bar.as_ref().map_or(0.0, |b| b.width() as f32);
                bw > 0.0 && p.x() >= 0.0 && p.x() <= bw && p.y() >= 0.0 && p.y() <= BAR_HEIGHT as f32
            }) || (bar_point.is_none() && point.is_some_and(|p| p.y() < 0.0)));
        let at = if on_bar {
            self.bar_slot_at_bar(point, bar_point)
        } else {
            self.slot_at(point)
        };
        let Some(at) = at else {
            return false;
        };
        let Some(key) = self.key_at(at) else {
            return false;
        };
        let repeat = match key.action {
            Action::Delete => {
                self.sink.send(Output::Delete);
                Some(self.repeat_delete())
            }
            Action::Char(c)
                if self.board.borrow().page() == layout::Page::Letters
                    && !self.board.borrow().ctrl()
                    && !self.is_composing() =>
            {
                layout::secondary_symbol(c)
                    .map(|sym| self.arm_long_press(sequence.clone(), at, sym))
            }
            _ => None,
        };
        let space_anchor_x = point.map_or(0.0, |p| p.x());
        self.touches.borrow_mut().push(Touch {
            sequence,
            began: at,
            began_point: point,
            over: Some(at),
            repeat,
            space_anchor_x,
            space_sliding: false,
            secondary: None,
        });
        if key.action == Action::Shift {
            self.apply(Action::Shift);
        }
        self.show_pressed();
        true
    }

    #[cfg(test)]
    fn moved(
        self: &Rc<Self>,
        sequence: &Option<gdk::EventSequence>,
        point: Option<graphene::Point>,
    ) {
        self.moved_with_bar(sequence, point, None);
    }

    fn moved_with_bar(
        self: &Rc<Self>,
        sequence: &Option<gdk::EventSequence>,
        point: Option<graphene::Point>,
        bar_point: Option<graphene::Point>,
    ) {
        let mut cursor_steps: i32 = 0;
        {
            let mut touches = self.touches.borrow_mut();
            let Some(touch) = touches.iter_mut().find(|touch| touch.sequence == *sequence) else {
                return;
            };
            let began_key = self.key_at(touch.began);
            // 조합 중이 아니고 preedit 보고가 지원될 때만 스페이스 막대 좌우 슬라이드 커서 이동을 활성화한다
            if began_key
                .as_ref()
                .is_some_and(|key| key.action == Action::Space)
                && self.composition_gestures_allowed()
                && let Some(pt) = point
            {
                let (steps, new_anchor, active) = space_slide_steps(
                    touch.space_anchor_x,
                    pt.x(),
                    touch.space_sliding,
                    SPACE_SLIDE_START_PX,
                    SPACE_SLIDE_STEP_PX,
                );
                touch.space_anchor_x = new_anchor;
                touch.space_sliding = active;
                if active {
                    touch.over = Some(touch.began);
                    cursor_steps = steps;
                    // 슬라이드 중에는 일반 키 이탈 판정을 건너뛴다
                    drop(touches);
                    if cursor_steps != 0 {
                        let special = if cursor_steps > 0 {
                            Special::Right
                        } else {
                            Special::Left
                        };
                        for _ in 0..cursor_steps.unsigned_abs() {
                            self.sink.send(Output::Key(special));
                        }
                    }
                    return;
                }
            }
            // 길게 누르기·아래로 쓸어 내리기로 보조 기호가 확정되면 그 키에 고정한다
            if touch.secondary.is_some() {
                touch.over = Some(touch.began);
                return;
            }
            // 글자 쪽에서 아래로 쓸어 내리면 보조 기호로 즉시 전환한다 (preedit 보고 지원 + 비조합 시)
            if let (Some(start), Some(cur)) = (touch.began_point, point)
                && is_flick_down(start, cur)
                && self.board.borrow().page() == layout::Page::Letters
                && !self.board.borrow().ctrl()
                && self.composition_gestures_allowed()
                && let Some(Key {
                    action: Action::Char(c),
                    ..
                }) = began_key
                && let Some(sym) = layout::secondary_symbol(c)
            {
                stop(touch.repeat.take());
                touch.secondary = Some(sym);
                touch.over = Some(touch.began);
                drop(touches);
                self.show_pressed();
                return;
            }
            let under = if touch.began.0 == BAR_ROW {
                self.bar_slot_at_bar(point, bar_point)
            } else {
                self.slot_at(point)
            };
            let typing = |at| {
                self.key_at(at)
                    .is_some_and(|key| matches!(key.action, Action::Char(_)))
            };
            let over = match under {
                Some(at) if at == touch.began => Some(at),
                // 글자 키에서는 다른 글자 키로 밀 수 있다 (iPadOS)
                Some(at) if typing(touch.began) && typing(at) => Some(at),
                _ => None,
            };
            if over == touch.over {
                return;
            }
            touch.over = over;
            // 처음 키에서 벗어나면 지우기 되풀이 및 길게 누르기 타이머를 멈춘다
            if over != Some(touch.began) {
                stop(touch.repeat.take());
            }
        }
        let _ = cursor_steps;
        self.show_pressed();
    }

    #[cfg(test)]
    fn end(self: &Rc<Self>, sequence: &Option<gdk::EventSequence>, point: Option<graphene::Point>) {
        self.end_with_bar(sequence, point, None);
    }

    fn end_with_bar(
        self: &Rc<Self>,
        sequence: &Option<gdk::EventSequence>,
        point: Option<graphene::Point>,
        bar_point: Option<graphene::Point>,
    ) {
        if point.is_some() || bar_point.is_some() {
            self.moved_with_bar(sequence, point, bar_point);
        }
        let Some(touch) = self.take_touch(sequence) else {
            return;
        };
        stop(touch.repeat);
        self.show_pressed();
        // 스페이스 커서 슬라이드 후 떼기에서는 공백을 입력하지 않는다
        if touch.space_sliding {
            return;
        }
        if let Some(sym) = touch.secondary {
            self.apply(Action::Char(sym));
            return;
        }
        let Some(key) = touch.over.and_then(|at| self.key_at(at)) else {
            return;
        };
        match key.action {
            // 누를 때 했다
            Action::Delete | Action::Shift => {}
            Action::NextSource => call(&self.on_next_source),
            Action::Hide => call(&self.on_hide),
            Action::Expand => {
                self.expand(!self.candidates.is_expanded());
                self.refresh_bar();
            }
            action => self.apply(action),
        }
    }

    /// 글자 키를 일정 시간 길게 누르면 보조 기호로 전환하고 미리 보기 풍선을 갱신한다
    fn arm_long_press(
        self: &Rc<Self>,
        sequence: Option<gdk::EventSequence>,
        at: (usize, u8),
        symbol: char,
    ) -> Rc<Cell<Option<glib::SourceId>>> {
        let source = Rc::new(Cell::new(None));
        let (weak, slot) = (Rc::downgrade(self), source.clone());
        let timer = glib::timeout_add_local_once(LONG_PRESS_DELAY, move || {
            slot.set(None);
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if !inner.composition_gestures_allowed()
                || inner.board.borrow().page() != layout::Page::Letters
                || inner.board.borrow().ctrl()
            {
                return;
            }
            let mut activated = false;
            {
                let mut touches = inner.touches.borrow_mut();
                if let Some(touch) = touches
                    .iter_mut()
                    .find(|t| t.sequence == sequence && t.began == at && t.over == Some(at))
                {
                    touch.secondary = Some(symbol);
                    activated = true;
                }
            }
            if activated {
                inner.show_pressed();
            }
        });
        source.set(Some(timer));
        source
    }

    /// 후보를 글자판 자리에 펼치거나 접는다. 펼친 동안 글자판은 보이지 않고 눌리지 않는다
    fn expand(&self, expanded: bool) {
        if self.candidates.is_expanded() == expanded {
            return;
        }
        self.cancel_all();
        self.candidates.set_expanded(expanded);
        // 감추면(set_visible) 자리까지 없어져 판이 줄어든다
        self.grid.set_opacity(if expanded { 0.0 } else { 1.0 });
        self.grid.set_can_target(!expanded);
        self.grid
            .update_state(&[gtk::accessible::State::Hidden(expanded)]);
        let cb = self.on_expand_changed.borrow().clone();
        if let Some(cb) = cb {
            cb(expanded);
        }
    }

    fn is_composing(&self) -> bool {
        !self.candidates.is_empty() || self.preedit_active.get()
    }

    fn composition_gestures_allowed(&self) -> bool {
        self.preedit_supported.get() && !self.is_composing()
    }

    /// 조합(후보·preedit)이 시작되면 스페이스 슬라이드와 글자 키 길게 누르기/보조 기호만 해제하고,
    /// 일반 키 입력(손가락을 떼는 순간 문자 출력)은 끊지 않는다
    fn cancel_composition_incompatible_gestures(&self) {
        let mut touches = self.touches.borrow_mut();
        let mut idx = 0;
        while idx < touches.len() {
            if touches[idx].space_sliding {
                let removed = touches.remove(idx);
                stop(removed.repeat);
                continue;
            }
            let began = touches[idx].began;
            let is_char = self
                .key_at(began)
                .is_some_and(|key| matches!(key.action, Action::Char(_)));
            if is_char {
                stop(touches[idx].repeat.take());
                touches[idx].secondary = None;
            }
            idx += 1;
        }
        drop(touches);
        self.show_pressed();
    }

    fn strip(&self) -> Strip {
        if self.candidates.is_empty() {
            Strip::Empty
        } else if self.candidates.is_expanded() {
            Strip::Expanded
        } else {
            Strip::Row
        }
    }

    fn cancel(&self, sequence: &Option<gdk::EventSequence>) {
        if let Some(touch) = self.take_touch(sequence) {
            stop(touch.repeat);
            self.show_pressed();
        }
    }

    fn cancel_all(&self) {
        for touch in self.touches.take() {
            stop(touch.repeat);
        }
        if let Some(nav) = &self.nav_strip {
            nav.puck.reset();
        }
        self.show_pressed();
    }

    fn take_touch(&self, sequence: &Option<gdk::EventSequence>) -> Option<Touch> {
        let mut touches = self.touches.borrow_mut();
        let index = touches
            .iter()
            .position(|touch| touch.sequence == *sequence)?;
        Some(touches.remove(index))
    }

    /// 키의 일을 하고, 보낼 것이 있으면 보내고, 배열이 바뀌었으면 다시 그린다
    fn apply(self: &Rc<Self>, action: Action) {
        let outcome = self.board.borrow_mut().press(action, Instant::now());
        if let Some(output) = outcome.output {
            self.sink.send(output);
            if output == Output::Return {
                call(&self.on_return);
            }
        }
        if outcome.redraw {
            self.rebuild();
        }
    }

    /// 지우기를 누르고 있는 동안 되풀이한다. 돌려준 칸의 원천을 지우면 멈춘다
    fn repeat_delete(self: &Rc<Self>) -> Rc<Cell<Option<glib::SourceId>>> {
        let source = Rc::new(Cell::new(None));
        let (weak, slot) = (Rc::downgrade(self), source.clone());
        let first = glib::timeout_add_local_once(REPEAT_DELAY, move || {
            let Some(inner) = weak.upgrade() else {
                slot.set(None);
                return;
            };
            inner.sink.send(Output::Delete);
            let weak = Rc::downgrade(&inner);
            let (repeated, finished) = (Cell::new(1), slot.clone());
            // 이 원천은 끝나므로 칸에는 되풀이 원천을 둔다
            slot.set(Some(glib::timeout_add_local(REPEAT_INTERVAL, move || {
                let Some(inner) = weak.upgrade().filter(|_| repeated.get() < MAX_REPEATS) else {
                    // 스스로 끝나는 원천이므로 칸을 비운다 (멈출 때 없는 원천을 지우지 않는다)
                    finished.set(None);
                    return glib::ControlFlow::Break;
                };
                repeated.set(repeated.get() + 1);
                inner.sink.send(Output::Delete);
                glib::ControlFlow::Continue
            })));
        });
        source.set(Some(first));
        source
    }

    /// 누르는 손가락 아래의 키를 눌린 모양으로 두고, 마지막에 누른 글자 키의 미리 보기를 띄운다
    fn show_pressed(&self) {
        let touches = self.touches.borrow();
        let placed = self.placed.borrow();
        for key in placed.iter() {
            if touches.iter().any(|touch| touch.over == Some(key.at)) {
                key.slot.add_css_class("pressed");
            } else {
                key.slot.remove_css_class("pressed");
            }
        }
        let typing = touches.iter().rev().find_map(|touch| {
            placed
                .iter()
                .find(|key| Some(key.at) == touch.over && matches!(key.key.action, Action::Char(_)))
                .map(|key| (key, touch.secondary))
        });
        match typing {
            Some((key, secondary)) => self.show_preview(key, secondary),
            None => self.preview.set_visible(false),
        }
    }

    fn show_preview(&self, key: &Placed, secondary: Option<char>) {
        // 보이는 키는 칸에서 둘레의 여백(KEY_MARGIN)을 뺀 자리다. 키를 다시 만든 직후에도 맞도록 격자로 셈한다
        let slot = self.slot_rect(key.at, key.key.width);
        let margin = KEY_MARGIN as f32;
        let origin = self.grid.compute_point(
            &self.host,
            &graphene::Point::new(slot.x() + margin, slot.y() + margin),
        );
        let (Face::Text(label, _), Some(origin)) = (&key.key.face, origin) else {
            self.preview.set_visible(false);
            return;
        };
        let shown_secondary = secondary.map(|sym| layout::shown(self.board.borrow().script(), sym));
        let preview_text = shown_secondary.as_deref().unwrap_or(label.as_str());
        let (face_width, face_height) = (slot.width() - 2.0 * margin, slot.height() - 2.0 * margin);
        let width = (face_width * PREVIEW_WIDTH).round();
        let height = (face_height * PREVIEW_HEIGHT).round();
        let room = (self.host.width() as f32 - width).max(0.0);
        let x = (origin.x() + (face_width - width) / 2.0).clamp(0.0, room);
        let y = (origin.y() - height - PREVIEW_GAP).max(0.0);
        self.preview.set_label(preview_text);
        self.preview.set_size_request(width as i32, height as i32);
        self.preview.set_margin_start(x as i32);
        self.preview.set_margin_top(y as i32);
        self.preview.set_visible(true);
    }

    fn active_columns(&self) -> u8 {
        match self.mode.get() {
            OskMode::Split => layout::SPLIT_COLUMNS,
            OskMode::Floating => COMPACT_COLUMNS,
            OskMode::Docked => COLUMNS,
        }
    }

    fn sync_hanja_btn(&self) {
        self.sync_floating_toolbar_budget();
    }

    fn sync_floating_toolbar_budget(&self) {
        let Some(toolbar) = &self.toolbar else {
            return;
        };
        if !self.shell_controls.get() {
            toolbar.hanja_btn.set_visible(false);
            toolbar.quick_paste_btn.set_visible(false);
            return;
        }
        let floating = self.mode.get() == OskMode::Floating;
        let want_hanja = floating && self.board.borrow().script() == Script::Hangul;
        let want_quick_paste = self.quick_paste_ready.get();
        if !floating {
            toolbar.hanja_btn.set_visible(false);
            toolbar.size_btn.set_visible(true);
            toolbar.quick_paste_btn.set_visible(want_quick_paste);
            return;
        }
        let has_puck_mode = self
            .nav_strip
            .as_ref()
            .is_some_and(|nav| nav.puck.scroll_supported());
        let (show_hanja, show_size, show_quick_paste) = floating_toolbar_visibility(
            self.target_width.get(),
            has_puck_mode,
            want_hanja,
            want_quick_paste,
        );
        toolbar.hanja_btn.set_visible(show_hanja);
        toolbar.size_btn.set_visible(show_size);
        toolbar.quick_paste_btn.set_visible(show_quick_paste);
    }

    fn sync_puck_mode_btn(&self) {
        let Some(toolbar) = &self.toolbar else {
            return;
        };
        let Some(nav) = &self.nav_strip else {
            toolbar.puck_mode_btn.set_visible(false);
            return;
        };
        let show = self.shell_controls.get()
            && self.mode.get() == OskMode::Floating
            && nav.puck.scroll_supported();
        toolbar.puck_mode_btn.set_visible(show);
        match nav.puck.mode() {
            JoystickMode::Cursor => {
                toolbar.puck_mode_btn.set_label("✥");
                toolbar.puck_mode_btn.remove_css_class("active");
            }
            JoystickMode::Scroll => {
                toolbar.puck_mode_btn.set_label("🖱");
                toolbar.puck_mode_btn.add_css_class("active");
            }
        }
        self.sync_floating_toolbar_budget();
    }

    fn sync_bar_host(&self) {
        let Some(bar) = &self.bar else {
            return;
        };
        let Some(floating_box) = &self.floating_bar_box else {
            return;
        };
        let floating = self.mode.get() == OskMode::Floating;
        let target_parent: gtk::Widget = if floating {
            floating_box.clone().upcast()
        } else {
            self.panel.clone().upcast()
        };
        if bar.parent().as_ref() != Some(&target_parent) {
            if let Some(prev) = bar.parent()
                && let Ok(bx) = prev.downcast::<gtk::Box>()
            {
                bx.remove(bar);
            }
            if floating {
                floating_box.append(bar);
            } else if let Some(toolbar) = &self.toolbar {
                self.panel.insert_child_after(bar, Some(&toolbar.container));
            } else {
                self.panel.prepend(bar);
            }
        }
        floating_box.set_visible(floating && !self.candidates.is_empty());
    }

    fn sync_mode_chrome(&self) {
        let mode = self.mode.get();
        let controls = self.shell_controls.get();
        match mode {
            OskMode::Floating => {
                self.panel.add_css_class("floating");
                self.panel.remove_css_class("split");
            }
            OskMode::Split => {
                self.panel.remove_css_class("floating");
                self.panel.add_css_class("split");
            }
            OskMode::Docked => {
                self.panel.remove_css_class("floating");
                self.panel.remove_css_class("split");
            }
        }
        if let Some(toolbar) = &self.toolbar {
            let (glyph, label_id) = match mode {
                OskMode::Floating => ("❐", "keyboard-mode-floating"),
                OskMode::Docked => ("▬", "keyboard-mode-docked"),
                OskMode::Split => ("◫", "keyboard-mode-split"),
            };
            let label = self.tr.get(label_id);
            if let Some(custom) = self.mode_label_override.borrow().as_deref() {
                toolbar.mode_btn.set_label(custom);
            } else {
                toolbar.mode_btn.set_label(glyph);
            }
            toolbar.mode_btn.set_tooltip_text(Some(&label));
            toolbar
                .mode_btn
                .update_property(&[gtk::accessible::Property::Label(&label)]);
            let draggable = controls && mode == OskMode::Floating;
            toolbar.drag_handle.set_can_target(draggable);
            toolbar.drag_pill.set_visible(draggable);
            toolbar.container.set_spacing(if mode == OskMode::Floating { 2 } else { 4 });
            toolbar
                .quick_paste_text
                .set_max_width_chars(if mode == OskMode::Floating { 6 } else { 18 });
        }
        if let Some(grip) = &self.resize_grip {
            grip.set_visible(controls && mode == OskMode::Floating);
        }
        if let Some(nav) = &self.nav_strip {
            nav.container.set_visible(controls && mode != OskMode::Floating);
        }
        self.sync_bar_host();
        self.sync_puck_mode_btn();
        self.sync_floating_toolbar_budget();
        self.sync_palm_guard();
    }

    /// 격자 좌표에서 그 자리 키의 칸. 격자는 46칸(분체 모드에서는 64칸) × 4줄의 같은 크기 칸이므로 셈으로 안다. 키를 다시 만든
    /// 직후(Shift를 누른 뒤 등)에는 새 위젯이 다음 프레임에야 배치되므로, 위젯의 자리를 읽으면 빨리 친 키가 다른 키로 간다.
    /// 단축 줄은 키 격자 바로 위이고 칸의 너비가 같다
    fn slot_rect(&self, at: (usize, u8), width: u8) -> graphene::Rect {
        let column = self.grid.width() as f32 / f32::from(self.active_columns());
        if at.0 == BAR_ROW {
            return graphene::Rect::new(
                f32::from(at.1) * column,
                -(BAR_HEIGHT as f32),
                f32::from(width) * column,
                BAR_HEIGHT as f32,
            );
        }
        let row = self.grid.height() as f32 / 4.0;
        graphene::Rect::new(
            f32::from(at.1) * column,
            at.0 as f32 * row,
            f32::from(width) * column,
            row,
        )
    }

    /// 그 점의 키 자리. 먼저 그 점의 줄을 정하고 그 줄에서 가장 가까운 키를 고른다: 둘째 줄의 들여쓴 자리는 a(ㅁ)다.
    /// 판의 여백이나 키 사이의 틈을 눌러도 키다. 분체 모드의 가운데 투명 틈은 어느 키로도 잡지 않는다
    fn slot_at(&self, point: Option<graphene::Point>) -> Option<(usize, u8)> {
        let point = point?;
        let row_height = self.grid.height() as f32 / 4.0;
        if row_height <= 0.0 {
            return None;
        }
        if self.mode.get() == OskMode::Split {
            let column = self.grid.width() as f32 / f32::from(layout::SPLIT_COLUMNS);
            let gap_start = f32::from(layout::SPLIT_LEFT_COLUMNS) * column;
            let gap_end =
                f32::from(layout::SPLIT_LEFT_COLUMNS + layout::SPLIT_GAP_COLUMNS) * column;
            if point.x() >= gap_start && point.x() <= gap_end {
                return None;
            }
        }
        let row = (point.y() / row_height).floor().clamp(0.0, 3.0) as usize;
        // 悬浮单手舱 Row-4 集成摇杆区域排除非键点击，防止 grid 事件控制器抢夺/双击摇杆触摸
        if let Some((puck_row, puck_col, puck_w)) = self.nav_puck_span.get()
            && row == puck_row
        {
            let column = self.grid.width() as f32 / f32::from(self.active_columns());
            let puck_start = f32::from(puck_col) * column;
            let puck_end = f32::from(puck_col + puck_w) * column;
            if point.x() >= puck_start && point.x() <= puck_end {
                return None;
            }
        }
        let mut nearest: Option<((usize, u8), f32)> = None;
        for key in self.placed.borrow().iter().filter(|key| key.at.0 == row) {
            let bounds = self.slot_rect(key.at, key.key.width);
            let distance = (bounds.x() - point.x())
                .max(point.x() - (bounds.x() + bounds.width()))
                .max(0.0);
            if nearest.is_none_or(|(_, best)| distance < best) {
                nearest = Some((key.at, distance));
            }
        }
        nearest.map(|(at, _)| at)
    }

    /// 그 점의 단축 줄 단추 자리. 단축 줄 자체 좌표(`bar_point`)가 있으면 护掌 열 너비에 영향받지 않는
    /// 단축 줄 실제 너비로 판정한다. 단위 테스트 등에서는 격자 상대 좌표(`point`)로 폴백한다.
    fn bar_slot_at_bar(
        &self,
        point: Option<graphene::Point>,
        bar_point: Option<graphene::Point>,
    ) -> Option<(usize, u8)> {
        if let (Some(bar), Some(bp)) = (&self.bar, bar_point) {
            let bw = bar.width() as f32;
            if bw > 0.0 {
                let column = bw / f32::from(self.active_columns());
                return self
                    .placed
                    .borrow()
                    .iter()
                    .filter(|key| key.at.0 == BAR_ROW)
                    .find(|key| {
                        let rect = graphene::Rect::new(
                            f32::from(key.at.1) * column,
                            0.0,
                            f32::from(key.key.width) * column,
                            BAR_HEIGHT as f32,
                        );
                        rect.contains_point(&bp)
                    })
                    .map(|key| key.at);
            }
        }
        let point = point?;
        self.placed
            .borrow()
            .iter()
            .filter(|key| key.at.0 == BAR_ROW)
            .find(|key| self.slot_rect(key.at, key.key.width).contains_point(&point))
            .map(|key| key.at)
    }

    fn key_at(&self, at: (usize, u8)) -> Option<Key> {
        self.placed
            .borrow()
            .iter()
            .find(|key| key.at == at)
            .map(|key| key.key.clone())
    }

    fn effective_row_height(&self) -> i32 {
        if let Some(override_px) = self.row_override.get() {
            return override_px.clamp(24, 120);
        }
        let screen_h = self.screen_height.get();
        if screen_h > 0 {
            scaled_row_height(screen_h, self.scale.get())
        } else {
            ((f64::from(MIN_ROW) * self.scale.get()).round() as i32)
                .clamp(MIN_SCALED_ROW, MAX_SCALED_ROW)
        }
    }

    fn sync_palm_guard(&self) {
        let Some(palm) = &self.palm_guard else {
            return;
        };
        let px = self.palm_guard_px.get();
        let floating = self.mode.get() == OskMode::Floating;
        let show = self.shell_controls.get() && px > 0 && floating;
        let hand = self.hand.get();
        palm.left_col.set_size_request(px, -1);
        palm.right_col.set_size_request(px, -1);
        palm.left_col.set_visible(show && hand == HandSide::Left);
        palm.right_col.set_visible(show && hand == HandSide::Right);
        // If Floating mode hides the last visible Ctrl control (no NavStrip and no PalmGuard),
        // disarm any pending one-shot Ctrl so the next letter does not unexpectedly fire a chord.
        if floating && !show && self.board.borrow().ctrl() {
            self.board.borrow_mut().drop_ctrl();
            self.sync_ctrl_style();
        }
    }

    fn sync_hand_layout(&self) {
        let Some(nav) = &self.nav_strip else {
            return;
        };
        match self.hand.get() {
            HandSide::Right => {
                nav.container.reorder_child_after(nav.puck.widget(), Some(&nav.keys_box));
            }
            HandSide::Left => {
                nav.container.reorder_child_after(&nav.keys_box, Some(nav.puck.widget()));
            }
        }
    }

    /// 띠와 판의 크기를 줄 높이에 맞춘다. 셸의 창은 크기가 그대로여야 미끄러지는 동안 창 크기가 바뀌지 않는다
    fn resize(&self) {
        let row = self.row.get();
        if let Some(room) = &self.room {
            let extra_top = if self.shell_controls.get() {
                TOOLBAR_HEIGHT
            } else {
                0
            };
            let (top_room, panel_h) = if self.mode.get() == OskMode::Floating {
                (
                    preview_room_floating(row, extra_top),
                    panel_height(row) + extra_top,
                )
            } else {
                let extra_bottom = if self.shell_controls.get() {
                    NAV_STRIP_HEIGHT
                } else {
                    0
                };
                (
                    preview_room_with_extra(row, extra_top),
                    panel_with_bar_height(row) + extra_top + extra_bottom,
                )
            };
            room.set_size_request(-1, top_room);
            if let Some(floating_box) = &self.floating_bar_box {
                floating_box.set_margin_top((top_room - BAR_HEIGHT).max(0));
            }
            self.root.set_size_request(-1, top_room + panel_h);
        }
    }

    /// 지금 쪽의 키를 모두 새로 만든다 (쪽, Shift, 입력 소스, 크기, 내놓는 명령이 바뀌었을 때). 누르던 손가락은 자리로
    /// 다시 찾는다
    fn rebuild(&self) {
        let mode = self.mode.get();
        let puck_on_left = self.hand.get() == HandSide::Right;
        let target_puck_span = (mode == OskMode::Floating)
            .then_some((3usize, if puck_on_left { 0u8 } else { 34u8 }, 6u8));
        let keep_puck_in_place = self.nav_strip.as_ref().is_some_and(|nav| {
            target_puck_span.is_some()
                && self.nav_puck_span.get() == target_puck_span
                && nav.puck.canvas().parent().as_ref()
                    == Some(self.grid.upcast_ref::<gtk::Widget>())
        });
        let puck_widget = self
            .nav_strip
            .as_ref()
            .map(|nav| nav.puck.canvas().clone().upcast::<gtk::Widget>());

        // Keep NavPuck attached in-place when its grid span hasn't changed (prevents GrabBroken
        // during multi-touch Shift/Ctrl + joystick drag); otherwise detach only if moving.
        if !keep_puck_in_place
            && let Some(nav) = &self.nav_strip
            && (mode == OskMode::Floating
                || nav.puck.canvas().parent().as_ref()
                    == Some(self.grid.upcast_ref::<gtk::Widget>()))
        {
            nav.puck.detach_canvas();
        }
        let mut child = self.grid.first_child();
        while let Some(c) = child {
            let next = c.next_sibling();
            if !(keep_puck_in_place && puck_widget.as_ref() == Some(&c)) {
                self.grid.remove(&c);
            }
            child = next;
        }
        self.nav_puck_span.set(None);
        let rows = match mode {
            OskMode::Split => self.board.borrow().split_rows(self.globe.get()),
            OskMode::Floating => self
                .board
                .borrow()
                .compact_rows(self.globe.get(), puck_on_left),
            OskMode::Docked => self.board.borrow().rows(self.globe.get()),
        };
        let mut placed = Vec::new();
        self.rebuild_bar(&mut placed);
        for (row_index, row) in rows.iter().enumerate() {
            let mut column = 0u8;
            for slot in row {
                match slot {
                    Slot::Key(key) => {
                        let slot_widget = self.key_widget(key, false);
                        self.grid.attach(
                            &slot_widget,
                            i32::from(column),
                            row_index as i32,
                            i32::from(key.width),
                            1,
                        );
                        placed.push(Placed {
                            slot: slot_widget,
                            key: key.clone(),
                            at: (row_index, column),
                        });
                    }
                    Slot::NavPuck(width) => {
                        self.nav_puck_span.set(Some((row_index, column, *width)));
                        if let Some(nav) = &self.nav_strip {
                            let canvas = nav.puck.canvas();
                            canvas.add_css_class("integrated");
                            let row_h = self.row.get();
                            let vmargin = if row_h < 32 {
                                (row_h / 10).clamp(1, KEY_MARGIN)
                            } else {
                                KEY_MARGIN
                            };
                            let inner_h = (row_h - 2 * vmargin).max(16);
                            canvas.set_size_request(-1, inner_h);
                            canvas.set_margin_top(vmargin);
                            canvas.set_margin_bottom(vmargin);
                            if !keep_puck_in_place {
                                canvas.set_hexpand(true);
                                canvas.set_vexpand(true);
                                canvas.set_margin_start(KEY_MARGIN);
                                canvas.set_margin_end(KEY_MARGIN);
                                self.grid.attach(
                                    canvas,
                                    i32::from(column),
                                    row_index as i32,
                                    i32::from(*width),
                                    1,
                                );
                            }
                        }
                    }
                    Slot::Gap(width) if matches!(mode, OskMode::Split | OskMode::Floating) => {
                        // 분체 모드 가운데 투명 틈과 悬浮 40칸 둘째 줄 들여쓰기(Gap(2))의 열 너비를 정확히 유지한다
                        let gap = gtk::Box::builder()
                            .can_target(false)
                            .accessible_role(gtk::AccessibleRole::Presentation)
                            .hexpand(true)
                            .build();
                        self.grid.attach(
                            &gap,
                            i32::from(column),
                            row_index as i32,
                            i32::from(*width),
                            1,
                        );
                    }
                    Slot::Gap(_) | Slot::Candidates(_) => {}
                }
                column += slot.width();
            }
        }
        if mode != OskMode::Floating
            && let Some(nav) = &self.nav_strip
        {
            nav.puck.restore_to_cluster();
        }
        self.placed.replace(placed);
        self.sync_ctrl_style();
        self.show_pressed();
    }

    fn sync_ctrl_style(&self) {
        let ctrl_on = self.board.borrow().ctrl();
        if let Some(nav) = &self.nav_strip {
            if ctrl_on {
                nav.ctrl_btn.add_css_class("on");
            } else {
                nav.ctrl_btn.remove_css_class("on");
            }
        }
        if let Some(palm) = &self.palm_guard {
            for btn in [&palm.left_buttons[2], &palm.right_buttons[2]] {
                if ctrl_on {
                    btn.add_css_class("on");
                } else {
                    btn.remove_css_class("on");
                }
            }
        }
    }

    /// 단축 줄만 새로 만든다. 후보는 글자를 칠 때마다 나고 없어지므로 글자판까지 다시 만들지 않는다
    fn refresh_bar(&self) {
        let mut placed = self.placed.take();
        placed.retain(|key| key.at.0 != BAR_ROW);
        self.rebuild_bar(&mut placed);
        self.placed.replace(placed);
        self.show_pressed();
    }

    /// 단축 줄의 단추를 새로 만든다. 격자는 놓인 칸만 세므로 빈 칸도 채워 46칸(분체 모드 64칸)을 지킨다: 내놓지 않는 단추의 자리가
    /// 비어 있어도 다른 단추가 움직이지 않는다
    fn rebuild_bar(&self, placed: &mut Vec<Placed>) {
        let Some(bar) = &self.bar else {
            return;
        };
        while let Some(child) = bar.first_child() {
            bar.remove(&child);
        }
        let mut column = 0u8;
        let ctrl = self.board.borrow().ctrl();
        // 한글이면 붙여넣기 옆에 한자 키를 둔다
        let hanja = self.board.borrow().script() == Script::Hangul;
        let (commands, console) = (self.commands.get(), self.console.get());
        let bar_slots = match self.mode.get() {
            OskMode::Split => layout::split_bar(commands, hanja, console, ctrl, self.strip()),
            OskMode::Floating => layout::compact_bar(hanja, self.strip()),
            OskMode::Docked => layout::bar(commands, hanja, console, ctrl, self.strip()),
        };
        for slot in bar_slots {
            let widget: gtk::Widget = match &slot {
                Slot::Key(key) => {
                    let widget = self.key_widget(key, true);
                    placed.push(Placed {
                        slot: widget.clone(),
                        key: key.clone(),
                        at: (BAR_ROW, column),
                    });
                    widget.upcast()
                }
                Slot::Gap(_) | Slot::NavPuck(_) => {
                    let gap = gtk::Box::builder()
                        .can_target(false)
                        .accessible_role(gtk::AccessibleRole::Presentation)
                        .hexpand(true)
                        .build();
                    gap.set_size_request(-1, BAR_HEIGHT);
                    gap.upcast()
                }
                // 밀어 둔 자리를 지키도록 같은 위젯을 다시 놓는다
                Slot::Candidates(_) => self.candidates.row().clone(),
            };
            bar.attach(&widget, i32::from(column), 0, i32::from(slot.width()), 1);
            column += slot.width();
        }
        if let Some(floating_box) = &self.floating_bar_box {
            floating_box.set_visible(
                self.mode.get() == OskMode::Floating && !self.candidates.is_empty(),
            );
        }
    }

    /// 칸 하나: 누를 자리이고 접근성 단추인 칸 안에 보이는 키. 단축 줄(`on_bar`)의 단추는 키의 바탕이 없다
    fn key_widget(&self, key: &Key, on_bar: bool) -> gtk::Box {
        let mut classes = vec![if on_bar { "osk-bar-button" } else { "osk-key" }];
        if key.function && !on_bar {
            classes.push("function");
        }
        if key.on {
            classes.push("on");
        }
        let face = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .vexpand(true)
            .css_classes(classes)
            .build();
        let name = match (&key.face, key.name) {
            (_, Some(name)) => self.tr.get(name.message_id()),
            (Face::Text(label, _), None) => label.clone(),
            _ => String::new(),
        };
        match &key.face {
            Face::Text(label, hint) => {
                let primary_builder = gtk::Label::builder()
                    .label(label)
                    .vexpand(true)
                    .valign(gtk::Align::Center)
                    .accessible_role(gtk::AccessibleRole::Presentation);
                let primary = if !on_bar && self.mode.get() == OskMode::Floating {
                    primary_builder
                        .ellipsize(gtk::pango::EllipsizeMode::End)
                        .width_chars(1)
                        .build()
                } else {
                    primary_builder.build()
                };
                if let Some(hint) = hint {
                    let hint_lbl = gtk::Label::builder()
                        .label(hint.to_string())
                        .css_classes(["osk-hint"])
                        .accessible_role(gtk::AccessibleRole::Presentation)
                        .build();
                    if !on_bar && self.mode.get() == OskMode::Floating {
                        // Overlay hint in top-right corner without inflating calibrated row height
                        hint_lbl.set_halign(gtk::Align::End);
                        hint_lbl.set_valign(gtk::Align::Start);
                        hint_lbl.set_can_target(false);
                        let ov = gtk::Overlay::builder()
                            .hexpand(true)
                            .vexpand(true)
                            .child(&primary)
                            .build();
                        ov.add_overlay(&hint_lbl);
                        ov.set_measure_overlay(&hint_lbl, false);
                        face.append(&ov);
                    } else {
                        face.append(&hint_lbl);
                        face.append(&primary);
                    }
                } else {
                    face.append(&primary);
                }
            }
            Face::Icon(icon) => {
                let px = if !on_bar && self.mode.get() == OskMode::Floating {
                    let target_w = self.target_width.get();
                    let palm_w = if self.shell_controls.get() && self.palm_guard_px.get() > 0 {
                        self.palm_guard_px.get() + 2
                    } else {
                        0
                    };
                    let max_icon_w = if target_w > 0 {
                        let avail_grid_w = (target_w - palm_w - 8).max(80);
                        let column_w = avail_grid_w / i32::from(self.active_columns());
                        (column_w * i32::from(key.width) - 2).max(10)
                    } else {
                        20
                    };
                    (self.row.get() - 4).min(max_icon_w).clamp(10, 20)
                } else {
                    ICON_SIZE
                };
                face.append(&icon_widget(*icon, px));
            }
            Face::Blank => {
                // 스페이스 막대의 입력 소스 이름. 접근성 이름은 그대로 "스페이스"다
                if key.action == Action::Space
                    && let Some(label) = self.space_label.borrow().as_deref()
                {
                    let sb = gtk::Label::builder()
                        .label(label)
                        .vexpand(true)
                        .valign(gtk::Align::Center)
                        .css_classes(["osk-space-label"])
                        .accessible_role(gtk::AccessibleRole::Presentation);
                    let space_lbl = if self.mode.get() == OskMode::Floating {
                        sb.ellipsize(gtk::pango::EllipsizeMode::End)
                            .width_chars(1)
                            .build()
                    } else {
                        sb.build()
                    };
                    face.append(&space_lbl);
                }
            }
        }
        let slot = gtk::Box::builder()
            .accessible_role(gtk::AccessibleRole::Button)
            .css_classes(["osk-slot"])
            .hexpand(true)
            .focusable(false)
            .build();
        slot.set_size_request(-1, if on_bar { BAR_HEIGHT } else { self.row.get() });
        slot.append(&face);
        slot.update_property(&[gtk::accessible::Property::Label(&name)]);
        slot
    }
}

/// 기능 키의 그림. 아이콘 테마에 없으면(개발 중 이미지 밖) 글자로 보인다
fn icon_widget(icon: Icon, pixel_size: i32) -> gtk::Widget {
    let found = gdk::Display::default()
        .is_some_and(|display| gtk::IconTheme::for_display(&display).has_icon(icon.icon_name()));
    // 키의 이름은 칸(접근성 단추)에 단다. 그림과 대체 글자는 접근성 트리에 따로 나오지 않는다
    if found {
        gtk::Image::builder()
            .icon_name(icon.icon_name())
            .pixel_size(pixel_size)
            .vexpand(true)
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build()
            .upcast()
    } else {
        gtk::Label::builder()
            .label(icon.fallback())
            .vexpand(true)
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build()
            .upcast()
    }
}

/// 이벤트 자리를 격자 좌표로. 이벤트는 표면 좌표다
fn grid_point(grid: &gtk::Grid, event: &gdk::Event) -> Option<graphene::Point> {
    let (x, y) = event.position()?;
    let native = grid.native()?;
    let (dx, dy) = native.surface_transform();
    native.upcast_ref::<gtk::Widget>().compute_point(
        grid,
        &graphene::Point::new((x - dx) as f32, (y - dy) as f32),
    )
}

fn stop(repeat: Option<Rc<Cell<Option<glib::SourceId>>>>) {
    if let Some(source) = repeat.and_then(|repeat| repeat.take()) {
        source.remove();
    }
}

/// 처리기를 부른다. 처리기가 키보드를 다시 부를 수 있으므로 빌린 것을 놓고 부른다
fn call(handler: &RefCell<Option<Rc<dyn Fn()>>>) {
    let handler = handler.borrow().clone();
    if let Some(handler) = handler {
        handler();
    }
}

thread_local! {
    static STYLE_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// 키보드 CSS를 화면에 한 번 단다. 앱의 CSS(토큰 포함) 다음에 단다
fn install_style() {
    if STYLE_INSTALLED.with(|installed| installed.replace(true)) {
        return;
    }
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(STYLE);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Compute responsive visibility `(show_hanja, show_size, show_quick_paste)` for optional
/// Floating toolbar controls so essential controls (`wing`, `tuner`, `mode`, `drag_pill`,
/// `puck_mode`, `hand`, `hide`, `resize_grip`) never overflow even at the narrowest 2.75x 58mm
/// pod width (`227 px`).
///
/// Exact GTK4 CSS outer widths in `.osk.floating`:
/// - panel + toolbar horizontal padding: `8 + 4 = 12 px`
/// - compact icon button (`min-width: 18px; padding: 0 1px`): `20 px` (`+ 2 px` spacing = `22 px`)
/// - compact drag pill (`min-width: 10px`): `10 px`
/// - 6 core buttons + drag pill + 6 gaps + 12px padding = `154 px` (`176 px` with `puck_mode`)
pub fn floating_toolbar_visibility(
    target_width: i32,
    has_puck_mode: bool,
    want_hanja: bool,
    want_quick_paste: bool,
) -> (bool, bool, bool) {
    if target_width <= 0 {
        return (want_hanja, true, want_quick_paste);
    }
    const BASE_NO_PUCK: i32 = 154;
    const BTN_STEP: i32 = 22;
    const QUICK_PASTE_STEP: i32 = 76;
    let base = BASE_NO_PUCK + if has_puck_mode { BTN_STEP } else { 0 };
    let mut rem = (target_width - base).max(0);
    let show_hanja = want_hanja && rem >= BTN_STEP;
    if show_hanja {
        rem -= BTN_STEP;
    }
    let show_size = rem >= BTN_STEP;
    if show_size {
        rem -= BTN_STEP;
    }
    let show_quick_paste = want_quick_paste && rem >= QUICK_PASTE_STEP;
    (show_hanja, show_size, show_quick_paste)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Command;

    #[test]
    fn keys_are_big_enough_to_touch_and_fit_the_screen() {
        // 1280×800(VM): 줄 68px, 판 280px (화면의 35%), 키 60px
        assert_eq!(row_height(800), 68);
        assert_eq!(panel_height(68), 280);
        // 대상 기기(2944×1840, 200%): 1472×920
        assert_eq!(row_height(920), 78);
        // 작은 화면에서도 키(줄 - 위아래 여백)가 44px 이상이고, 큰 화면(세로)에서도 너무 커지지 않는다
        assert_eq!(row_height(400), MIN_ROW);
        const { assert!(MIN_ROW - 2 * KEY_MARGIN >= 44) };
        assert_eq!(row_height(1472), MAX_ROW);
        // 단축 줄이 있는 판: 1280×800에서 328px(화면의 41%). 단추의 누를 자리도 44px 이상이다
        assert_eq!(panel_with_bar_height(68), 328);
        const { assert!(BAR_HEIGHT >= 44) };
    }

    #[test]
    fn the_preview_room_holds_a_top_row_bubble() {
        for row in MIN_ROW..=MAX_ROW {
            let key = (row - 2 * KEY_MARGIN) as f32;
            let bubble_top = PANEL_PADDING as f32 + BAR_HEIGHT as f32 + KEY_MARGIN as f32
                - PREVIEW_GAP
                - (key * PREVIEW_HEIGHT).round();
            // 풍선은 단축 줄을 덮고, 띠의 위쪽 끝(-preview_room) 안에 든다
            assert!(
                bubble_top >= -(preview_room(row) as f32),
                "row {row}: {bubble_top} < -{}",
                preview_room(row)
            );
        }
        assert_eq!(preview_room(68), 20);
        // 단축 줄이 들어와도 셸의 창 높이(띠와 판)는 그대로다(68 + 280): 띠가 그만큼 줄었다
        assert_eq!(preview_room(68) + panel_with_bar_height(68), 348);
        assert_eq!(preview_room(MAX_ROW) + panel_with_bar_height(MAX_ROW), 411);
    }

    #[test]
    fn scale_clamping_and_presets_work_cleanly() {
        assert_eq!(clamp_scale(0.5), MIN_SCALE);
        assert_eq!(clamp_scale(2.0), MAX_SCALE);
        assert_eq!(clamp_scale(f64::NAN), SCALE_MEDIUM);
        assert_eq!(clamp_scale(f64::INFINITY), SCALE_MEDIUM);
        assert_eq!(scale_preset_label(SCALE_SMALL), "S");
        assert_eq!(scale_preset_label(SCALE_MEDIUM), "M");
        assert_eq!(scale_preset_label(SCALE_LARGE), "L");
        assert_eq!(next_scale_preset(SCALE_SMALL), SCALE_MEDIUM);
        assert_eq!(next_scale_preset(SCALE_MEDIUM), SCALE_LARGE);
        assert_eq!(next_scale_preset(SCALE_LARGE), SCALE_SMALL);
        // TB375FC logical 920px: base row 78px
        assert_eq!(scaled_row_height(920, 1.0), 78);
        assert_eq!(scaled_row_height(920, SCALE_SMALL), 66);
        assert_eq!(scaled_row_height(920, SCALE_LARGE), 94);
        assert!(scaled_row_height(920, MIN_SCALE) >= MIN_SCALED_ROW);
        assert!(scaled_row_height(920, MAX_SCALE) <= MAX_SCALED_ROW);
    }

    #[test]
    fn space_slide_steps_tracks_threshold_direction_and_non_finite_guards() {
        // 임계값 미만 이동은 슬라이드를 켜지 않는다 (일반 스페이스 입력 유지)
        assert_eq!(space_slide_steps(100.0, 117.0, false, 18.0, 24.0), (0, 100.0, false));
        // 오른쪽 임계값 돌파 -> 즉시 +1, 기준점을 현재 위치로 갱신
        assert_eq!(space_slide_steps(100.0, 120.0, false, 18.0, 24.0), (1, 120.0, true));
        // 이후 24px마다 추가 이동
        assert_eq!(space_slide_steps(120.0, 143.0, true, 18.0, 24.0), (0, 120.0, true));
        assert_eq!(space_slide_steps(120.0, 145.0, true, 18.0, 24.0), (1, 144.0, true));
        // 왼쪽으로 50px 되돌아가면 -2 스텝
        assert_eq!(space_slide_steps(144.0, 94.0, true, 18.0, 24.0), (-2, 96.0, true));
        // 비유한 좌표 및 잘못된 스텝 크기는 안전하게 무시
        assert_eq!(space_slide_steps(f32::NAN, 100.0, false, 18.0, 24.0), (0, 0.0, false));
        assert_eq!(space_slide_steps(100.0, f32::INFINITY, true, 18.0, 24.0), (0, 100.0, true));
        assert_eq!(space_slide_steps(100.0, 150.0, true, 18.0, 0.0), (0, 100.0, true));
    }

    #[test]
    fn flick_down_requires_predominantly_downward_drag() {
        let start = graphene::Point::new(100.0, 40.0);
        // 아래로 26px: 활성
        assert!(is_flick_down(start, graphene::Point::new(106.0, 66.0)));
        // 위로 쓸어 올리기 (단축 줄 방향): 비활성
        assert!(!is_flick_down(start, graphene::Point::new(100.0, -20.0)));
        // 가로 슬라이드 (다른 글자 키로 밀기): 비활성
        assert!(!is_flick_down(start, graphene::Point::new(150.0, 66.0)));
        // 짧은 터치 흔들림: 비활성
        assert!(!is_flick_down(start, graphene::Point::new(100.0, 55.0)));
    }

    /// 보낸 키를 적어 둔다
    struct Record(Rc<RefCell<Vec<Output>>>);

    impl KeySink for Record {
        fn send(&self, output: Output) {
            self.0.borrow_mut().push(output);
        }
    }

    /// 실제로 배치한 키 위에서 누르기를 따라간다. GTK가 화면을 열 수 있을 때만 돈다(`xvfb-run cargo test`).
    /// 화면이 없는 곳(CI)에서는 알리고 건너뛴다. GTK를 쓰는 시험은 이것 하나다(GTK는 한 스레드에서만 쓴다)
    #[test]
    fn presses_follow_the_finger_on_laid_out_keys() {
        if gtk::init().is_err() {
            eprintln!("no display; skipping the GTK keyboard test");
            return;
        }
        let sent = Rc::new(RefCell::new(Vec::new()));
        let keyboard = Keyboard::new(Rc::new(Record(sent.clone())), Room::Window);
        keyboard.set_screen_height(800);
        keyboard.set_globe(true);
        let hidden = Rc::new(Cell::new(0));
        let on_hide = hidden.clone();
        keyboard.connect_hide(move || on_hide.set(on_hide.get() + 1));
        let window = gtk::Window::new();
        window.set_default_size(1280, 360);
        window.set_child(Some(keyboard.widget()));
        window.present();
        keyboard.reveal();
        let inner = keyboard.0.clone();
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while inner.grid.width() < 1000 || !inner.revealer.is_child_revealed() {
            assert!(Instant::now() < deadline, "the keyboard was never laid out");
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        // 키를 다시 만든 뒤에도 프레임을 돌리지 않고 바로 누른다 (빨리 칠 때와 같다)
        let center = |at: (usize, u8)| {
            let width = inner
                .placed
                .borrow()
                .iter()
                .find(|key| key.at == at)
                .expect("a key there")
                .key
                .width;
            let bounds = inner.slot_rect(at, width);
            Some(graphene::Point::new(
                bounds.x() + bounds.width() / 2.0,
                bounds.y() + bounds.height() / 2.0,
            ))
        };
        let tap = |at| {
            inner.begin(None, center(at));
            inner.end(&None, center(at));
        };
        let take = || std::mem::take(&mut *sent.borrow_mut());
        // 글자 쪽 (QWERTY): q는 (0줄, 0칸), w는 (0, 4), 삭제는 (0, 40), a는 (1, 2), Return은 (1, 38),
        // Shift는 (2, 0), 지구본은 (3, 0), .?123은 (3, 4), 스페이스는 (3, 9), 가리기는 (3, 42)
        tap((0, 0));
        assert_eq!(take(), [Output::Char('q')]);
        // 누르는 동안 미리 보기가 그 글자로 뜨고, 떼면 사라진다
        inner.begin(None, center((0, 4)));
        assert!(inner.preview.is_visible());
        assert_eq!(inner.preview.label(), "w");
        inner.end(&None, center((0, 4)));
        assert!(!inner.preview.is_visible());
        assert_eq!(take(), [Output::Char('w')]);
        // Shift 한 번은 다음 글자 하나만
        tap((2, 0));
        tap((0, 0));
        tap((0, 0));
        assert_eq!(take(), [Output::Char('Q'), Output::Char('q')]);
        // 글자 키에서 다른 글자 키로 밀면 뗀 키를 친다
        inner.begin(None, center((0, 0)));
        inner.moved(&None, center((0, 4)));
        inner.end(&None, center((0, 4)));
        assert_eq!(take(), [Output::Char('w')]);
        // 기능 키(Return)에서 벗어나 떼면 아무것도 하지 않는다
        inner.begin(None, center((1, 38)));
        inner.end(&None, center((0, 36)));
        assert_eq!(take(), []);
        // 둘째 줄의 들여쓴 자리를 누르면 가장 가까운 a다
        let indent = center((1, 2)).map(|point| graphene::Point::new(4.0, point.y()));
        inner.begin(None, indent);
        inner.end(&None, indent);
        assert_eq!(take(), [Output::Char('a')]);
        // 삭제는 누를 때 보낸다. 바로 떼면 되풀이하지 않는다
        inner.begin(None, center((0, 40)));
        assert_eq!(take(), [Output::Delete]);
        inner.end(&None, center((0, 40)));
        assert_eq!(take(), []);
        // 누르고 있으면 0.5초 뒤부터 되풀이하고, 뗀 이벤트를 놓쳐도 상한(시험은 5번)에서 멈춘다
        inner.begin(None, center((0, 40)));
        let until = Instant::now() + REPEAT_DELAY + REPEAT_INTERVAL * (MAX_REPEATS + 5);
        while Instant::now() < until {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(take().len(), 2 + MAX_REPEATS as usize - 1);
        inner.end(&None, center((0, 40)));
        assert_eq!(take(), []);
        // 숫자 쪽에서 스페이스를 치면 글자 쪽으로 돌아온다
        tap((3, 4));
        tap((0, 0));
        tap((3, 9));
        tap((0, 0));
        assert_eq!(
            take(),
            [Output::Char('1'), Output::Char(' '), Output::Char('q')]
        );
        // 한글 배열에서 같은 자리는 두벌식 자모의 라틴 글자다 (ㅂ → q, Shift ㅃ → Q)
        keyboard.set_script(Script::Hangul);
        tap((2, 0));
        tap((0, 0));
        assert_eq!(take(), [Output::Char('Q')]);
        // 단축 줄: 왼쪽 끝의 단추를 누른 자리에서 떼면 명령을 보낸다
        tap((BAR_ROW, 0));
        assert_eq!(take(), [Output::Command(Command::Cut)]);
        tap((BAR_ROW, 3));
        assert_eq!(take(), [Output::Command(Command::Copy)]);
        tap((BAR_ROW, 6));
        assert_eq!(take(), [Output::Command(Command::Paste)]);
        // 누를 자리는 줄 전체의 높이다
        assert!(inner.slot_rect((BAR_ROW, 0), 3).height() >= 44.0);
        // 단추에서 벗어나 떼면 아무것도 하지 않는다. 다른 단추로 밀어도 그 단추를 하지 않는다
        inner.begin(None, center((BAR_ROW, 6)));
        inner.end(&None, center((BAR_ROW, 3)));
        assert_eq!(take(), []);
        // 단축 줄 아래 키로 밀어도 하지 않는다
        inner.begin(None, center((BAR_ROW, 6)));
        inner.end(&None, center((0, 8)));
        assert_eq!(take(), []);
        // 단축 줄의 빈 곳을 눌러도 아무 일이 없다 (가장 가까운 단추가 아니다)
        let blank = Some(graphene::Point::new(600.0, -20.0));
        inner.begin(None, blank);
        inner.end(&None, blank);
        assert_eq!(take(), []);
        // 맨 윗줄 글자 키에서 위로 밀어 단축 줄 위에서 떼도 그 글자다 (단축 줄이 없을 때와 같다)
        inner.begin(None, center((0, 0)));
        let above = center((0, 0)).map(|point| graphene::Point::new(point.x(), -20.0));
        inner.moved(&None, above);
        inner.end(&None, above);
        assert_eq!(take(), [Output::Char('q')]);
        // 내놓지 않는 단추(암호 칸의 오려두기·복사하기)는 없고 그 자리를 눌러도 아무 일이 없다. 붙여넣기는 그 자리에 있다
        keyboard.set_commands(Commands {
            cut: false,
            copy: false,
            paste: true,
        });
        let gone = Some(graphene::Point::new(40.0, -24.0));
        inner.begin(None, gone);
        inner.end(&None, gone);
        assert_eq!(take(), []);
        tap((BAR_ROW, 6));
        assert_eq!(take(), [Output::Command(Command::Paste)]);
        keyboard.set_commands(Commands::default());
        tap((BAR_ROW, 0));
        assert_eq!(take(), [Output::Command(Command::Cut)]);
        candidates_take_the_empty_part_of_the_bar(&keyboard, &context, &tap);
        assert_eq!(take(), []);
        // 단축 줄이 있어도 판은 키보드의 높이에 든다 (셸이 이 높이를 입력 영역으로 둔다)
        assert_eq!(keyboard.heights(), (20, 328));
        // 키보드 가리기
        tap((3, 42));
        assert_eq!(hidden.get(), 1);
        // 숨기면 누르던 키를 그만둔다
        inner.begin(None, center((0, 0)));
        keyboard.conceal();
        inner.end(&None, center((0, 0)));
        assert_eq!(take(), []);
        window.destroy();
        typing_into_the_focused_field_of_the_window(&context);
        floating_227px_pod_with_globe_and_palm_guard_keeps_hide_and_resize_within_bounds(&context);
        floating_multi_scale_visual_and_allocation_regression(&context);
    }

    /// 후보 줄과 펼침 판. 위 시험에서 부른다
    fn candidates_take_the_empty_part_of_the_bar(
        keyboard: &Keyboard,
        context: &glib::MainContext,
        tap: &dyn Fn((usize, u8)),
    ) {
        let inner = &keyboard.0;
        // 후보가 놓일 때까지 기다린다. 기계가 바쁘면 200ms에 다 놓이지 않는다
        let settle = || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(200)
                || (inner.candidates.row_bounds(0, &inner.grid).width() <= 0.0
                    && start.elapsed() < Duration::from_secs(5))
            {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let offer = |serial, texts: &[&str], highlighted| {
            keyboard.set_candidates(Candidates {
                serial,
                texts: texts.iter().map(|text| (*text).to_owned()).collect(),
                highlighted,
            });
        };
        let bar = |action| {
            inner
                .placed
                .borrow()
                .iter()
                .find(|key| key.at.0 == BAR_ROW && key.key.action == action)
                .map(|key| key.at)
        };
        keyboard.set_console_keys(false);
        assert_eq!(bar(Action::Expand), None);
        let (size, grid) = (keyboard.heights(), inner.grid.height());
        let many: Vec<String> = (0..90).map(|index| format!("候选{index}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        offer(1, &many, Some(0));
        settle();
        // 한글이면 한자 키 오른쪽에서 시작한다. 칸의 너비는 정수라 남는 픽셀은 왼쪽 칸들이 하나씩 더 갖는다
        let at_column = |x: f32, column: f32| {
            (x - column * inner.grid.width() as f32 / f32::from(COLUMNS)).abs() < 4.0
        };
        let hanja = Action::Key(layout::Special::Hanja);
        assert_eq!(bar(hanja), Some((BAR_ROW, 9)));
        let first = inner.candidates.row_bounds(0, &inner.grid);
        assert!(at_column(first.x(), 12.0), "{first:?}");
        // 그 밖에는 붙여넣기 오른쪽에서 시작하고, 펼치는 단추는 오른쪽 끝이다. 다른 단추는 그대로다
        keyboard.set_script(Script::Pinyin);
        settle();
        assert_eq!(bar(hanja), None);
        let first = inner.candidates.row_bounds(0, &inner.grid);
        assert!(at_column(first.x(), 9.0), "{first:?}");
        assert!(first.width() >= 44.0 && first.height() >= 44.0, "{first:?}");
        assert_eq!(bar(Action::Command(Command::Paste)), Some((BAR_ROW, 6)));
        assert_eq!(bar(Action::Expand), Some((BAR_ROW, 43)));
        // 후보가 많아도 창과 글자판의 크기는 그대로다
        assert_eq!((keyboard.heights(), inner.grid.height()), (size, grid));
        assert_eq!(inner.host.width(), 1280);
        // 고를 후보를 줄 밖으로 옮기면 보이게 민다
        offer(1, &many, Some(40));
        settle();
        let highlighted = inner.candidates.row_bounds(40, inner.candidates.row());
        assert!(
            highlighted.x() >= 0.0
                && highlighted.x() + highlighted.width()
                    <= inner.candidates.row().width() as f32 + 1.0,
            "{highlighted:?}"
        );
        // 새 후보는 처음부터 보이고, 남는 위젯은 숨는다
        offer(2, &["你好", "你", "尼"], Some(0));
        settle();
        assert_eq!(inner.candidates.row_texts(), ["你好", "你", "尼"]);
        assert!(at_column(
            inner.candidates.row_bounds(0, &inner.grid).x(),
            9.0
        ));
        // 펼치면 글자판 자리에 모두 놓이고 글자판은 눌리지 않는다. 다시 누르면 접는다
        offer(3, &many, Some(0));
        tap((BAR_ROW, 43));
        settle();
        assert!(inner.candidates.is_expanded());
        assert_eq!(inner.candidates.row_texts().len(), 60);
        assert_eq!(inner.candidates.sheet_len(), 90);
        assert!(!inner.grid.can_target());
        assert_eq!((keyboard.heights(), inner.grid.height()), (size, grid));
        tap((BAR_ROW, 43));
        assert!(!inner.candidates.is_expanded() && inner.grid.can_target());
        // 후보가 없어지면 접고 단추도 없앤다
        tap((BAR_ROW, 43));
        offer(4, &[], None);
        assert!(!inner.candidates.is_expanded() && inner.grid.can_target());
        assert_eq!(bar(Action::Expand), None);
        keyboard.set_console_keys(true);
    }

    /// 잠금 화면처럼 창 안에 넣은 키보드는 그 창의 포커스를 가진 칸에 바로 넣는다 (EditableKeys). 위 시험에서 이어
    /// 부른다(GTK는 한 스레드에서만 쓴다)
    fn typing_into_the_focused_field_of_the_window(context: &glib::MainContext) {
        let window = gtk::Window::new();
        window.set_default_size(1280, 800);
        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let entry = gtk::PasswordEntry::new();
        entry.set_vexpand(true);
        column.append(&entry);
        let overlay = gtk::Overlay::builder().child(&column).build();
        window.set_child(Some(&overlay));
        let keyboard = Keyboard::new(
            Rc::new(crate::EditableKeys::new(&window)),
            Room::Embedded(overlay.clone()),
        );
        keyboard.set_screen_height(800);
        column.append(keyboard.widget());
        let activated = Rc::new(Cell::new(0));
        let on_activate = activated.clone();
        entry.connect_activate(move |_| on_activate.set(on_activate.get() + 1));
        window.present();
        entry.grab_focus();
        keyboard.reveal();
        let inner = keyboard.0.clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        while inner.grid.width() < 1000 || !inner.revealer.is_child_revealed() {
            assert!(Instant::now() < deadline, "the keyboard was never laid out");
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        let tap = |at: (usize, u8), width: u8| {
            let bounds = inner.slot_rect(at, width);
            let point = Some(graphene::Point::new(
                bounds.x() + bounds.width() / 2.0,
                bounds.y() + bounds.height() / 2.0,
            ));
            inner.begin(None, point);
            inner.end(&None, point);
        };
        // q, w, Shift+e, 삭제(누를 때 지운다), 스페이스
        tap((0, 0), 4);
        tap((0, 4), 4);
        tap((2, 0), 5);
        tap((0, 8), 4);
        assert_eq!(entry.text(), "qwE");
        tap((0, 40), 6);
        assert_eq!(entry.text(), "qw");
        tap((3, 4), 28);
        assert_eq!(entry.text(), "qw ");
        // Return은 칸의 기본 동작(잠금 화면: 암호 확인)
        tap((1, 38), 8);
        assert_eq!(activated.get(), 1);
        // 잠금·로그인 화면의 키보드에는 단축 줄이 없고, 판은 네 줄의 높이다. 명령이 와도 칸을 건드리지 않는다
        assert!(inner.bar.is_none());
        assert_eq!(keyboard.heights(), (0, panel_height(68)));
        assert!(
            inner
                .placed
                .borrow()
                .iter()
                .all(|key| !matches!(key.key.action, Action::Command(_)))
        );
        keyboard.set_commands(Commands::default());
        crate::EditableKeys::new(&window).send(Output::Command(Command::Paste));
        assert_eq!(entry.text(), "qw ");
        // 막아 둔 칸(암호를 확인하는 동안)에는 넣지 않는다
        entry.set_sensitive(false);
        tap((0, 0), 4);
        assert_eq!(entry.text(), "qw ");
        window.destroy();
    }

    #[test]
    fn floating_toolbar_budget_fits_narrowest_227px_pod_with_all_optional_controls() {
        // 2.75x scale, 58mm width => 227px logical width: core controls (176px) + Hanja (22px)
        // + Size (22px) = 220px <= 227px; quick paste cleanly yields instead of pushing grip off-screen.
        let (hanja, size, paste) = floating_toolbar_visibility(227, true, true, true);
        assert!(hanja, "Hangul Hanja key should still fit at 227px");
        assert!(size, "Size preset button should still fit at 227px");
        assert!(
            !paste,
            "Quick paste chip must yield at 227px so hide/resize grip never overflow"
        );

        // At 300px (e.g. 1.5x / 2.0x normal pod), all optional controls fit simultaneously.
        let (hanja, size, paste) = floating_toolbar_visibility(300, true, true, true);
        assert_eq!((hanja, size, paste), (true, true, true));

        // Ultra-narrow defensive guard (< 198px): even optional buttons yield to protect core controls.
        let (hanja, size, paste) = floating_toolbar_visibility(180, true, true, true);
        assert_eq!((hanja, size, paste), (false, false, false));
    }

    /// 2.75x 58mm (227px) 极限窄宽 + 多输入法 Globe + 39px 护掌列 + Hangul + QuickPaste 真实 GTK4 分配回归验证
    fn floating_227px_pod_with_globe_and_palm_guard_keeps_hide_and_resize_within_bounds(
        context: &glib::MainContext,
    ) {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(STYLE);
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            let icons_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../shell/data/icons");
            let theme = gtk::IconTheme::for_display(&display);
            theme.add_search_path(&icons_dir);
            assert!(
                theme.has_icon("org.buntos.KeyGlobe-symbolic"),
                "bundled KeyGlobe SVG icon must resolve from {}",
                icons_dir.display()
            );
        }
        let sent = Rc::new(RefCell::new(Vec::new()));
        let keyboard = Keyboard::new(Rc::new(Record(sent)), Room::Window);
        keyboard.enable_shell_controls();
        keyboard.set_screen_height(920);
        keyboard.set_mode(OskMode::Floating);
        keyboard.set_globe(true);
        keyboard.set_scroll_supported(true);
        keyboard.set_script(Script::Hangul);
        keyboard.set_quick_paste(Some("hello world"));
        keyboard.set_palm_guard_px(39);
        keyboard.set_row_height_override(Some(25));
        keyboard.set_target_width(227);
        keyboard.reveal();

        let (top_room, panel_h) = keyboard.heights();
        let total_h = top_room + panel_h;
        keyboard.widget().set_size_request(227, total_h);

        let fixed = gtk::Fixed::new();
        fixed.put(keyboard.widget(), 0.0, 0.0);
        let window = gtk::Window::builder()
            .default_width(300)
            .default_height(total_h + 40)
            .child(&fixed)
            .build();
        window.present();

        let inner = &keyboard.0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while (inner.panel.width() <= 0 || !inner.revealer.is_child_revealed())
            && Instant::now() < deadline
        {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..20 {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }

        let toolbar = inner.toolbar.as_ref().expect("window mode has toolbar");
        assert!(toolbar.hide_btn.is_visible(), "hide button must stay visible");
        assert!(
            toolbar.resize_grip.is_visible(),
            "resize grip must stay visible"
        );
        let panel_w = inner.panel.width();
        assert!(
            panel_w <= 227,
            "narrow 2.75x 58mm pod with globe + 39px palm guard must not inflate beyond 227px (got {panel_w}px)"
        );
        let hide_bounds = toolbar
            .hide_btn
            .compute_bounds(&inner.panel)
            .expect("hide bounds");
        let grip_bounds = toolbar
            .resize_grip
            .compute_bounds(&inner.panel)
            .expect("grip bounds");
        assert!(
            hide_bounds.x() + hide_bounds.width() <= 227.5,
            "hide button right edge must stay within 227px (got {:?})",
            hide_bounds
        );
        assert!(
            grip_bounds.x() + grip_bounds.width() <= 227.5,
            "resize grip right edge must stay within 227px (got {:?})",
            grip_bounds
        );
        window.destroy();
    }

    /// Multi-scale (1.5x live TB375FC 1963x1227, 2.0x 1472x920, 2.75x 1070x669) Xvfb GTK4
    /// visual & allocation regression: verifies zero key overlap, zero grid clipping, non-overlapping
    /// toolbar controls, zero-shift on-demand candidates, and decoupled CSS surface opacity.
    fn floating_multi_scale_visual_and_allocation_regression(context: &glib::MainContext) {
        struct Case {
            label: &'static str,
            screen_h: i32,
            target_w: i32,
            row_h: i32,
            palm_guard_px: i32,
            expect_paste_visible: bool,
        }
        let cases = [
            // TB375FC 1.5x (2944x1840 -> 1963x1227): 64mm pod ≈ 460px, 42px rows, 10mm palm guard ≈ 72px
            Case {
                label: "1.5x-64mm-42px",
                screen_h: 1227,
                target_w: 460,
                row_h: 42,
                palm_guard_px: 72,
                expect_paste_visible: true,
            },
            // TB375FC 2.0x (2944x1840 -> 1472x920): 64mm pod ≈ 345px, 31px rows, 10mm palm guard ≈ 54px
            Case {
                label: "2.0x-64mm-31px",
                screen_h: 920,
                target_w: 345,
                row_h: 31,
                palm_guard_px: 54,
                expect_paste_visible: true,
            },
            // TB375FC 2.75x (2944x1840 -> 1070x669): 58mm pod ≈ 227px, 24px compact rows, 39px palm guard
            Case {
                label: "2.75x-58mm-24px",
                screen_h: 669,
                target_w: 227,
                row_h: 24,
                palm_guard_px: 39,
                expect_paste_visible: false,
            },
        ];

        for case in cases {
            let sent = Rc::new(RefCell::new(Vec::new()));
            let keyboard = Keyboard::new(Rc::new(Record(sent)), Room::Window);
            keyboard.enable_shell_controls();
            keyboard.set_screen_height(case.screen_h);
            keyboard.set_mode(OskMode::Floating);
            keyboard.set_globe(true);
            keyboard.set_scroll_supported(true);
            keyboard.set_script(Script::Hangul);
            keyboard.set_quick_paste(Some("TB375FC-regression"));
            keyboard.set_palm_guard_px(case.palm_guard_px);
            keyboard.set_row_height_override(Some(case.row_h));
            keyboard.set_target_width(case.target_w);
            keyboard.set_panel_opacity(0.65);
            keyboard.reveal();

            let (top_before, panel_h_before) = keyboard.heights();
            let total_h = top_before + panel_h_before;
            keyboard.widget().set_size_request(case.target_w, total_h);

            let fixed = gtk::Fixed::new();
            fixed.put(keyboard.widget(), 0.0, 0.0);
            let window = gtk::Window::builder()
                .default_width(case.target_w + 80)
                .default_height(total_h + 80)
                .child(&fixed)
                .build();
            window.present();

            let inner = &keyboard.0;
            let deadline = Instant::now() + Duration::from_secs(5);
            while (inner.panel.width() <= 0
                || inner.grid.width() <= 0
                || !inner.revealer.is_child_revealed())
                && Instant::now() < deadline
            {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..20 {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }

            // 1. Panel width must not inflate beyond target_w
            let panel_w = inner.panel.width();
            let panel_h = inner.panel.height();
            assert!(
                panel_w > 0 && panel_w <= case.target_w,
                "[{}] panel width {}px exceeded target {}px",
                case.label,
                panel_w,
                case.target_w
            );
            assert!(panel_h > 0, "[{}] panel height must be positive", case.label);

            // 2. Decoupled CSS surface opacity keeps panel widget opacity at 1.0 and installs dynamic CSS rules
            assert!(
                (inner.panel.opacity() - 1.0).abs() < 1e-6,
                "[{}] panel widget opacity must stay 1.0 under decoupled CSS alpha",
                case.label
            );
            assert!(
                inner.panel.has_css_class("osk-surface-alpha"),
                "[{}] panel must carry osk-surface-alpha class at 0.65 opacity",
                case.label
            );
            assert!(
                inner
                    .panel_opacity
                    .get()
                    .is_some_and(|v| (v - 0.65).abs() < 1e-6),
                "[{}] panel_opacity must be recorded as 0.65, got {:?}",
                case.label,
                inner.panel_opacity.get()
            );
            {
                let prov_guard = inner.opacity_provider.borrow();
                let (_, provider) = prov_guard
                    .as_ref()
                    .expect("set_panel_opacity(0.65) must install dynamic CSS provider");
                let css_text = provider.to_string();
                assert!(
                    css_text.contains("65%") && css_text.contains("69%"),
                    "[{}] opacity CSS provider missing expected 65%/69% alpha rules: {css_text}",
                    case.label
                );
            }

            // 3. All visible toolbar controls stay inside panel H+V bounds and never overlap each other
            let toolbar = inner.toolbar.as_ref().expect("window mode has toolbar");
            assert!(toolbar.hide_btn.is_visible(), "[{}] hide_btn hidden", case.label);
            assert!(
                toolbar.resize_grip.is_visible(),
                "[{}] resize_grip hidden",
                case.label
            );
            assert_eq!(
                toolbar.quick_paste_btn.is_visible(),
                case.expect_paste_visible,
                "[{}] unexpected quick_paste_btn visibility",
                case.label
            );
            let max_x = panel_w as f32 + 0.5;
            let max_y = panel_h as f32 + 0.5;
            let toolbar_controls: [(&str, &gtk::Widget); 10] = [
                ("hide_btn", toolbar.hide_btn.upcast_ref()),
                ("resize_grip", toolbar.resize_grip.upcast_ref()),
                ("quick_paste_btn", toolbar.quick_paste_btn.upcast_ref()),
                ("size_btn", toolbar.size_btn.upcast_ref()),
                ("wing_btn", toolbar.wing_btn.upcast_ref()),
                ("tuner_btn", toolbar.tuner_btn.upcast_ref()),
                ("mode_btn", toolbar.mode_btn.upcast_ref()),
                ("hand_btn", toolbar.hand_btn.upcast_ref()),
                ("hanja_btn", toolbar.hanja_btn.upcast_ref()),
                ("puck_mode_btn", toolbar.puck_mode_btn.upcast_ref()),
            ];
            let mut visible_toolbar_bounds: Vec<(&str, graphene::Rect)> = Vec::new();
            for (name, w) in toolbar_controls {
                let expected_visible = if name == "quick_paste_btn" {
                    case.expect_paste_visible
                } else {
                    true
                };
                assert_eq!(
                    w.is_visible(),
                    expected_visible,
                    "[{}] unexpected visibility for toolbar control {}",
                    case.label,
                    name
                );
                if !expected_visible {
                    continue;
                }
                let b = w
                    .compute_bounds(&inner.panel)
                    .unwrap_or_else(|| panic!("[{}] {} missing panel bounds", case.label, name));
                assert!(
                    b.width() > 0.0 && b.height() > 0.0,
                    "[{}] toolbar control {} has non-positive bounds {:?}",
                    case.label,
                    name,
                    b
                );
                assert!(
                    b.x() >= -0.5
                        && b.y() >= -0.5
                        && b.x() + b.width() <= max_x
                        && b.y() + b.height() <= max_y,
                    "[{}] toolbar control {} {:?} clipped outside panel ({panel_w}x{panel_h})",
                    case.label,
                    name,
                    b
                );
                visible_toolbar_bounds.push((name, b));
            }
            let expected_toolbar_count = if case.expect_paste_visible { 10 } else { 9 };
            assert_eq!(
                visible_toolbar_bounds.len(),
                expected_toolbar_count,
                "[{}] expected {} visible toolbar controls, got {}",
                case.label,
                expected_toolbar_count,
                visible_toolbar_bounds.len()
            );
            for (i, (na, a)) in visible_toolbar_bounds.iter().enumerate() {
                for (nb, b) in visible_toolbar_bounds.iter().skip(i + 1) {
                    let ox = (a.x() + a.width()).min(b.x() + b.width()) - a.x().max(b.x());
                    let oy = (a.y() + a.height()).min(b.y() + b.height()) - a.y().max(b.y());
                    assert!(
                        ox <= 0.5 || oy <= 0.5,
                        "[{}] toolbar controls {} ({:?}) and {} ({:?}) overlap by ({ox:.1}, {oy:.1})",
                        case.label,
                        na,
                        a,
                        nb,
                        b
                    );
                }
            }

            // 4. All visible grid keys stay inside grid AND panel bounds with zero pairwise overlap,
            //    and required Globe (NextSource) + Return keys are present & visible
            let grid_w = inner.grid.width() as f32;
            let grid_h = inner.grid.height() as f32;
            let mut has_globe = false;
            let mut has_return = false;
            let key_bounds: Vec<(graphene::Rect, graphene::Rect)> = inner
                .placed
                .borrow()
                .iter()
                .filter(|p| p.at.0 != BAR_ROW && p.slot.is_visible())
                .map(|p| {
                    if p.key.action == Action::NextSource {
                        has_globe = true;
                    }
                    if p.key.action == Action::Return {
                        has_return = true;
                    }
                    let gb = p
                        .slot
                        .compute_bounds(&inner.grid)
                        .expect("placed grid key must have grid bounds");
                    let pb = p
                        .slot
                        .compute_bounds(&inner.panel)
                        .expect("placed grid key must have panel bounds");
                    (gb, pb)
                })
                .collect();
            assert!(has_globe, "[{}] Globe (NextSource) key missing or hidden", case.label);
            assert!(has_return, "[{}] Return key missing or hidden", case.label);
            assert!(
                key_bounds.len() >= 26,
                "[{}] expected at least 26 visible grid keys, got {}",
                case.label,
                key_bounds.len()
            );
            for (i, (a, ap)) in key_bounds.iter().enumerate() {
                assert!(
                    a.width() > 0.0 && a.height() > 0.0,
                    "[{}] key #{i} has non-positive bounds {:?}",
                    case.label,
                    a
                );
                assert!(
                    a.x() >= -0.5
                        && a.y() >= -0.5
                        && a.x() + a.width() <= grid_w + 0.5
                        && a.y() + a.height() <= grid_h + 0.5,
                    "[{}] key #{i} {:?} clipped outside grid ({grid_w}x{grid_h})",
                    case.label,
                    a
                );
                assert!(
                    ap.x() >= -0.5
                        && ap.y() >= -0.5
                        && ap.x() + ap.width() <= max_x
                        && ap.y() + ap.height() <= max_y,
                    "[{}] key #{i} {:?} clipped outside panel ({panel_w}x{panel_h})",
                    case.label,
                    ap
                );
                for (j, (b, _)) in key_bounds.iter().enumerate().skip(i + 1) {
                    let ox = (a.x() + a.width()).min(b.x() + b.width()) - a.x().max(b.x());
                    let oy = (a.y() + a.height()).min(b.y() + b.height()) - a.y().max(b.y());
                    assert!(
                        ox <= 0.5 || oy <= 0.5,
                        "[{}] keys #{i} ({:?}) and #{j} ({:?}) overlap by ({ox:.1}, {oy:.1})",
                        case.label,
                        a,
                        b
                    );
                }
            }

            // 5. On-demand candidates must actually allocate & render WITHOUT shifting panel/grid Y coordinates
            let panel_b_before = inner
                .panel
                .compute_bounds(keyboard.widget())
                .expect("panel bounds before candidates");
            let grid_b_before = inner
                .grid
                .compute_bounds(keyboard.widget())
                .expect("grid bounds before candidates");
            keyboard.set_candidates(Candidates {
                serial: 1,
                texts: vec!["你好".into(), "世界".into(), "测试".into()],
                highlighted: Some(0),
            });
            for _ in 0..20 {
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                !inner.candidates.is_empty(),
                "[{}] candidates unexpectedly empty after set_candidates",
                case.label
            );
            assert!(
                inner.candidates.row().is_visible()
                    && inner.candidates.row().width() > 0
                    && inner.candidates.row().height() > 0,
                "[{}] candidate strip not visible/allocated ({}x{})",
                case.label,
                inner.candidates.row().width(),
                inner.candidates.row().height()
            );
            let (top_with_cands, panel_h_with_cands) = keyboard.heights();
            assert_eq!(
                panel_h_with_cands, panel_h_before,
                "[{}] on-demand candidates shifted panel_h ({panel_h_before} -> {panel_h_with_cands})",
                case.label
            );
            assert!(
                top_with_cands >= top_before,
                "[{}] top_room shrunk when candidates appeared",
                case.label
            );
            let panel_b_after = inner
                .panel
                .compute_bounds(keyboard.widget())
                .expect("panel bounds after candidates");
            let grid_b_after = inner
                .grid
                .compute_bounds(keyboard.widget())
                .expect("grid bounds after candidates");
            assert!(
                (panel_b_after.y() - panel_b_before.y()).abs() <= 0.5
                    && (panel_b_after.height() - panel_b_before.height()).abs() <= 0.5,
                "[{}] panel shifted when candidates appeared: {:?} -> {:?}",
                case.label,
                panel_b_before,
                panel_b_after
            );
            assert!(
                (grid_b_after.y() - grid_b_before.y()).abs() <= 0.5,
                "[{}] grid Y shifted when candidates appeared: {:?} -> {:?}",
                case.label,
                grid_b_before,
                grid_b_after
            );

            window.destroy();
        }
    }
}

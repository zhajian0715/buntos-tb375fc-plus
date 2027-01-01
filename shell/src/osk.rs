// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 화면 키보드 창 (bunt-osk, 설계안 5.1·5.2절). 태블릿에서는 기본적으로 둥근 플로팅 창으로 뜨고,
//! 상단 도구 막대에서 플로팅/고정/분할 모드 전환, S/M/L 크기 프리셋, 모서리 연속 크기 조절(0.75x–1.35x),
//! 드래그 이동을 지원한다. 설정은 `~/.config/buntos/osk.toml`에 화면 비율로 저장되어 가로·세로 회전 시에도
//! 화면 안으로 안전하게 복원된다.

use std::{
    cell::{Cell, RefCell},
    fs,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use bunt_i18n::Translations;
use bunt_keyboard::{
    Candidates, Commands, CompositorKeyboard, InputMode, Keyboard, OskMode, Room, TOOLBAR_HEIGHT,
    TextInputEvent, clamp_scale, mode, next_scale_preset,
    rules::{Decision, Rules},
};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use gtk4_layer_shell::{Edge, Layer, LayerShell};
use serde::{Deserialize, Serialize};

use crate::{clipboard::ClipboardHistory, input_source::InputSources};

/// 빠른 붙여넣기 칩 최대 표시 글자 수 (한 줄 유지 및 도구 막대 폭 보호)
const QUICK_PASTE_MAX_CHARS: usize = 16;

/// 빠른 붙여넣기 칩 표시 정책 (fail-closed).
/// 활성 텍스트 칸 + 컴포지터 v3 명시적 quick_paste_eligible + edit_commands 모두 허용 +
/// 클립보드 기록 활성 + 화면 미잠금 + IME 후보·preedit 없음 + 텍스트 항목일 때만 허용한다.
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
/// 컴포지터가 알린 글 입력 상태를 처리하는 간격. GTK가 소켓에서 읽어 둔 이벤트를 이 간격으로 처리한다
const READ_TOUCH: Duration = Duration::from_millis(12);
const READ_POINTER: Duration = Duration::from_millis(150);
/// 키보드가 떠 있는 동안의 간격. 친 글자의 후보가 바로 따라 나와야 한다
const READ_TYPING: Duration = Duration::from_millis(10);
/// 글 입력이 꺼진 뒤 숨기까지 기다리는 시간. 다른 칸으로 옮기면 꺼졌다가 바로 켜진다
const HIDE_DELAY: Duration = Duration::from_millis(250);
/// 키보드 위로 비킨 창과 키보드 사이의 틈
const DIALOG_GAP: i32 = 16;
/// 플로팅 창과 화면 가장자리 사이의 안전 여백 (위쪽은 메뉴 막대 회피)
const FLOATING_MARGIN_X: i32 = 12;
const FLOATING_MARGIN_TOP: i32 = 40;
const FLOATING_MARGIN_BOTTOM: i32 = 12;
const FLOATING_MIN_WIDTH: i32 = 360;
const DEFAULT_POS_X_RATIO: f64 = 0.5;
const DEFAULT_POS_Y_RATIO: f64 = 0.92;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SavedMode {
    #[default]
    Floating,
    Docked,
    Split,
}

impl From<SavedMode> for OskMode {
    fn from(mode: SavedMode) -> Self {
        match mode {
            SavedMode::Floating => OskMode::Floating,
            SavedMode::Docked => OskMode::Docked,
            SavedMode::Split => OskMode::Split,
        }
    }
}

impl From<OskMode> for SavedMode {
    fn from(mode: OskMode) -> Self {
        match mode {
            OskMode::Floating => SavedMode::Floating,
            OskMode::Docked => SavedMode::Docked,
            OskMode::Split => SavedMode::Split,
        }
    }
}

fn default_scale() -> f64 {
    1.0
}

fn default_pos_x_ratio() -> f64 {
    DEFAULT_POS_X_RATIO
}

fn default_pos_y_ratio() -> f64 {
    DEFAULT_POS_Y_RATIO
}

/// 화면 키보드 사용자 설정 (`~/.config/buntos/osk.toml`).
/// 좌표는 회전 안전성을 위해 현재 모니터 가용 영역 대비 비율(0.0..=1.0)로 저장한다.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct OskConfig {
    #[serde(default)]
    mode: SavedMode,
    #[serde(default = "default_scale")]
    scale: f64,
    #[serde(default = "default_pos_x_ratio")]
    pos_x_ratio: f64,
    #[serde(default = "default_pos_y_ratio")]
    pos_y_ratio: f64,
}

impl Default for OskConfig {
    fn default() -> Self {
        Self {
            mode: SavedMode::Floating,
            scale: default_scale(),
            pos_x_ratio: default_pos_x_ratio(),
            pos_y_ratio: default_pos_y_ratio(),
        }
    }
}

impl OskConfig {
    fn sanitized(mut self) -> Self {
        self.scale = clamp_scale(self.scale);
        self.pos_x_ratio = if self.pos_x_ratio.is_finite() {
            self.pos_x_ratio.clamp(0.0, 1.0)
        } else {
            DEFAULT_POS_X_RATIO
        };
        self.pos_y_ratio = if self.pos_y_ratio.is_finite() {
            self.pos_y_ratio.clamp(0.0, 1.0)
        } else {
            DEFAULT_POS_Y_RATIO
        };
        self
    }

    fn load() -> Self {
        config_path()
            .map(|path| Self::load_from(&path))
            .unwrap_or_default()
    }

    fn load_from(path: &Path) -> Self {
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str::<Self>(&content)
            .map(Self::sanitized)
            .unwrap_or_default()
    }

    fn save(&self) {
        let Some(path) = config_path() else {
            return;
        };
        if let Err(err) = self.save_to(&path) {
            eprintln!("bunt-shell: failed to save osk config {}: {err}", path.display());
        }
    }

    fn save_to(&self, path: &Path) -> std::io::Result<()> {
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let clean = self.sanitized();
        let serialized = toml::to_string_pretty(&clean)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("toml.tmp.{}.{seq}", std::process::id()));
        // create_new(true)가 실패하면 기존 파일을 건드리지 않도록 생성 성공 이후에만 정리한다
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

fn config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("buntos").join("osk.toml"));
    }
    let home = std::env::var("HOME").ok().filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("buntos")
            .join("osk.toml"),
    )
}

fn next_mode(mode: OskMode) -> OskMode {
    match mode {
        OskMode::Floating => OskMode::Docked,
        OskMode::Docked => OskMode::Split,
        OskMode::Split => OskMode::Floating,
    }
}

/// 플로팅 창 너비 (화면 너비와 스케일에 비례, 안전 여백 내로 제한)
fn floating_window_width(screen_w: i32, scale: f64) -> i32 {
    let max_w = (screen_w - 2 * FLOATING_MARGIN_X).max(FLOATING_MIN_WIDTH);
    let base = (f64::from(screen_w) * 0.62).round().clamp(520.0, 960.0);
    (base * clamp_scale(scale))
        .round()
        .clamp(f64::from(FLOATING_MIN_WIDTH), f64::from(max_w)) as i32
}

/// 우하단 모서리 드래그 시작 스케일과 누적 변위(host 좌표계)로부터 새 스케일을 계산한다
fn compute_resized_scale(start_scale: f64, screen_w: i32, offset_x: f64, offset_y: f64) -> f64 {
    let base_w = (f64::from(screen_w) * 0.62).round().clamp(520.0, 960.0);
    let delta = if offset_x.is_finite() && offset_y.is_finite() {
        (offset_x + offset_y * 0.6) / base_w
    } else {
        0.0
    };
    clamp_scale(clamp_scale(start_scale) + delta)
}

/// 비율(0.0..=1.0)을 현재 화면 크기의 안전 영역 내 (left, top) 여백으로 변환한다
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

/// 현재 플로팅 (left, top) 여백을 회전 안전 비율(0.0..=1.0)로 역산한다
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
        DEFAULT_POS_X_RATIO
    };
    let yr = if avail_y > 0 {
        (f64::from(top - FLOATING_MARGIN_TOP) / f64::from(avail_y)).clamp(0.0, 1.0)
    } else {
        1.0
    };
    (xr, yr)
}

/// 플로팅 드래그 시작 위치와 GTK GestureDrag 누적 오프셋으로부터 새 (left, top) 위치를 계산한다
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

/// 창의 Wayland 입력 영역 사각형 목록을 계산한다.
/// 분체(Split) 모드에서는 가운데 투명 틈을 제외한 좌·우 두 사각형을 돌려주어 아래 앱으로 입력이 바로 통과한다.
/// 후보 펼침 판이 열렸을 때는 실제 후보 판이 덮는 글자판 영역(sheet_top..panel)만 전체 폭으로 복원하고,
/// 상단 단축 줄의 투명 중앙 틈(0..sheet_top)은 그대로 통과시킨다.
/// 극단적으로 좁은 창(왼쪽 날개 < 120px)에서만 상단 도구 막대 단추가 가려지지 않도록 도구 막대 띠를 추가한다.
#[allow(clippy::too_many_arguments)]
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
) -> Vec<(i32, i32, i32, i32)> {
    if width <= 0 || panel <= 0 {
        return Vec::new();
    }
    let y = dy + room;
    if mode == OskMode::Split
        && let Some((gap_start, gap_end)) = split_gap
    {
        let left_w = (f64::from(width) * gap_start.clamp(0.0, 1.0)).floor() as i32;
        let right_x = (f64::from(width) * gap_end.clamp(0.0, 1.0)).ceil() as i32;
        let right_w = (width - right_x).max(0);
        if candidates_expanded {
            let strip_h = sheet_top.clamp(0, panel);
            let sheet_h = panel - strip_h;
            let mut rects = Vec::with_capacity(4);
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
            return rects;
        }
        let mut rects = Vec::with_capacity(3);
        if left_w > 0 {
            rects.push((dx, y, left_w, panel));
        }
        if right_w > 0 {
            rects.push((dx + right_x, y, right_w, panel));
        }
        if left_w < 120 {
            rects.push((dx, y, width, TOOLBAR_HEIGHT.min(panel)));
        }
        return rects;
    }
    vec![(dx, y, width, panel)]
}

struct Inner {
    window: gtk::ApplicationWindow,
    keyboard: Keyboard,
    /// 컴포지터의 셸 전용 화면 키보드 프로토콜: 키를 보내고 글 입력 상태를 받는다
    compositor: CompositorKeyboard,
    sources: InputSources,
    clipboard: ClipboardHistory,
    rules: Cell<Rules>,
    config: Cell<OskConfig>,
    /// 현재 글 입력 활성 여부 (비활성 시 빠른 붙여넣기를 즉시 차단)
    text_input_active: Cell<bool>,
    /// 컴포지터 v3가 명시적으로 알린 빠른 붙여넣기 허용 여부 (초기 false = fail-closed)
    compositor_quick_paste_eligible: Cell<bool>,
    /// 컴포지터 v3가 발급한 빠른 붙여넣기 포커스 세대 번호 (0 = 미승인)
    quick_paste_generation: Cell<u32>,
    /// 현재 입력 칸에 대해 컴포지터가 명시적으로 알린 edit_commands (수신 전 None = fail-closed)
    last_commands: Cell<Option<Commands>>,
    /// 현재 입력기 후보 표시 여부 (조합 중에는 빠른 붙여넣기 칩을 숨긴다)
    has_candidates: Cell<bool>,
    /// 현재 입력기 preedit 조합 활성 여부 (v3)
    has_preedit: Cell<bool>,
    /// 현재 칩에 표시 중인 클립보드 항목 ID
    pending_quick_paste: Cell<Option<u64>>,
    /// 이미 한 번 붙여넣은 항목은 다시 띄우지 않는다
    dismissed_clipboard_id: Cell<Option<u64>>,
    /// 플로팅 모드 현재 여백
    floating_pos: Cell<(i32, i32)>,
    /// 플로팅 드래그 시작 시점의 여백 (GTK GestureDrag 누적 오프셋 기준)
    drag_start_pos: Cell<(i32, i32)>,
    /// 우하단 모서리 크기 조절 시작 시점의 스케일 (누적 오프셋 기준)
    resize_start_scale: Cell<f64>,
    /// 마지막으로 반영한 모니터 논리 크기 (회전 감지용)
    last_screen: Cell<(i32, i32)>,
    /// surface.connect_layout 안에서의 재진입 방지를 위한 지연 반영 플래그
    pending_layout: Cell<bool>,
    hide_timer: RefCell<Option<glib::SourceId>>,
    /// 글 입력 상태를 처리하는 타이머 (입력 모드마다 간격이 다르다)
    reader: RefCell<Option<glib::SourceId>>,
    /// 화면 키보드가 뜨거나 숨을 때 알리는 구독자 (메뉴 막대 수동 키보드 단추)
    listeners: RefCell<Vec<Box<dyn Fn(bool)>>>,
}

#[derive(Clone)]
pub struct Osk(Rc<Inner>);

impl Osk {
    /// 컴포지터가 화면 키보드 프로토콜을 주지 않으면(컴포지터가 셸로 띄우지 않았다) 키를 넣을 수 없으므로 띄우지 않는다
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
        let config = OskConfig::load();
        let initial_mode: OskMode = if compositor.supports_presentation() {
            config.mode.into()
        } else {
            OskMode::Docked
        };
        let keyboard = Keyboard::new(Rc::new(compositor.clone()), Room::Window);
        keyboard.enable_shell_controls();
        keyboard.set_mode(initial_mode);
        keyboard.set_scale(config.scale);

        // layer_window가 키보드를 받지 않게(KeyboardMode::None) 둔다
        keyboard.set_preedit_supported(compositor.supports_presentation());
        let window = crate::layer_window(app, NAMESPACE);
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        window.set_child(Some(keyboard.widget()));

        let osk = Self(Rc::new(Inner {
            window,
            keyboard,
            compositor,
            sources: sources.clone(),
            clipboard: clipboard.clone(),
            rules: Cell::default(),
            config: Cell::new(config),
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
            resize_start_scale: Cell::new(config.scale),
            last_screen: Cell::new((0, 0)),
            pending_layout: Cell::new(false),
            hide_timer: RefCell::default(),
            reader: RefCell::default(),
            listeners: RefCell::default(),
        }));
        osk.follow_sources();
        let weak_clip = Rc::downgrade(&osk.0);
        osk.0.clipboard.subscribe(move || {
            if let Some(inner) = weak_clip.upgrade() {
                Osk(inner).sync_quick_paste();
            }
        });
        osk.connect_keyboard();
        osk.clip_input();
        osk.apply_presentation();
        osk.0.compositor.watch_text_input();
        osk.read_every(READ_POINTER);
        // 입력 모드 구독이 화면 키보드를 셸이 끝날 때까지 붙든다(main은 Osk를 들고 있지 않는다)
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

    /// 사람이 수동으로 화면 키보드를 띄우거나 숨긴다
    pub fn toggle(&self) {
        self.read_text_input();
        self.decide(Rules::toggle_manual);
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

    /// 메뉴 막대의 수동 키보드 토글 단추. 자동 감지가 닿지 않는 원격 데스크톱·캔버스 앱에서도 한 번 눌러 띄운다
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

    /// 배열과 단축 줄의 콘솔 키는 지금 입력 소스를, 지구본 키와 스페이스 막대의 이름은 입력 소스가 둘 이상인지를 따른다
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
        self.0.keyboard.connect_mode_cycle(move || {
            if let Some(inner) = weak.upgrade() {
                Osk(inner).cycle_mode();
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
                    inner.resize_start_scale.set(inner.config.get().scale);
                }
            },
            move |dx, dy| {
                if let Some(inner) = weak_resize.upgrade() {
                    Osk(inner).resize_by(dx, dy);
                }
            },
            move || {
                if let Some(inner) = weak_resize_end.upgrade() {
                    inner.config.get().save();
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
        // 다 들어간 뒤에 창을 내린다. 그사이 다시 뜨게 됐으면 내리지 않는다
        let weak = Rc::downgrade(&self.0);
        self.0.keyboard.connect_concealed(move || {
            if let Some(inner) = weak.upgrade()
                && !inner.keyboard.is_revealed()
            {
                inner.window.set_visible(false);
            }
        });
    }

    /// 컴포지터가 v3 presentation을 지원하지 않으면(셸만 단독 핫리로드한 구 컴포지터) Docked로 고정한다
    fn effective_mode(&self) -> OskMode {
        if self.0.compositor.supports_presentation() {
            self.0.config.get().mode.into()
        } else {
            OskMode::Docked
        }
    }

    fn cycle_mode(&self) {
        if !self.0.compositor.supports_presentation() {
            return;
        }
        let mut cfg = self.0.config.get();
        let next = next_mode(cfg.mode.into());
        cfg.mode = next.into();
        self.0.config.set(cfg);
        self.0.keyboard.set_mode(next);
        self.apply_presentation();
        cfg.save();
    }

    fn cycle_size(&self) {
        let mut cfg = self.0.config.get();
        cfg.scale = next_scale_preset(cfg.scale);
        self.0.config.set(cfg);
        self.0.keyboard.set_scale(cfg.scale);
        self.apply_presentation();
        cfg.save();
    }

    /// GTK GestureDrag의 누적 오프셋을 드래그 시작 위치(`drag_start_pos`)에 더해 플로팅 위치를 갱신한다.
    fn drag_by(&self, dx: f64, dy: f64) {
        let inner = &self.0;
        let cfg = inner.config.get();
        if self.effective_mode() != OskMode::Floating {
            return;
        }
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let Some((screen_w, screen_h)) = monitor_size(&inner.window) else {
            return;
        };
        let (room, panel) = inner.keyboard.heights();
        let win_w = floating_window_width(screen_w, cfg.scale);
        let win_h = room + panel;
        let max_left = (screen_w - win_w - FLOATING_MARGIN_X).max(FLOATING_MARGIN_X);
        let max_top = (screen_h - win_h - FLOATING_MARGIN_BOTTOM).max(FLOATING_MARGIN_TOP);
        let (left, top) = apply_floating_drag(inner.drag_start_pos.get(), dx, dy, max_left, max_top);
        if (left, top) != inner.floating_pos.get() {
            inner.floating_pos.set((left, top));
            let kb = inner.keyboard.widget();
            kb.set_margin_start(left);
            kb.set_margin_top(top);
            self.apply_input_region();
        }
    }

    fn finish_drag(&self) {
        let inner = &self.0;
        let mut cfg = inner.config.get();
        if self.effective_mode() != OskMode::Floating {
            return;
        }
        if let Some((screen_w, screen_h)) = monitor_size(&inner.window) {
            let (room, panel) = inner.keyboard.heights();
            let win_w = floating_window_width(screen_w, cfg.scale);
            let win_h = room + panel;
            let (left, top) = inner.floating_pos.get();
            let (xr, yr) = origin_to_ratios(screen_w, screen_h, win_w, win_h, left, top);
            cfg.pos_x_ratio = xr;
            cfg.pos_y_ratio = yr;
            inner.config.set(cfg);
            cfg.save();
        }
    }

    fn resize_by(&self, offset_x: f64, offset_y: f64) {
        let inner = &self.0;
        let mut cfg = inner.config.get();
        if self.effective_mode() != OskMode::Floating {
            return;
        }
        let Some((screen_w, _)) = monitor_size(&inner.window) else {
            return;
        };
        let next_scale =
            compute_resized_scale(inner.resize_start_scale.get(), screen_w, offset_x, offset_y);
        if (next_scale - cfg.scale).abs() < 0.01 {
            return;
        }
        cfg.scale = next_scale;
        inner.config.set(cfg);
        inner.keyboard.set_scale(next_scale);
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

    /// 현재 모드(Floating/Docked/Split), 스케일, 회전 후 모니터 크기에 맞춰 앵커·여백·크기·블러·인셋을 동기화한다
    fn apply_presentation(&self) {
        let inner = &self.0;
        let cfg = inner.config.get();
        let mode = self.effective_mode();
        if inner.keyboard.mode() != mode {
            inner.keyboard.set_mode(mode);
        }
        if let Some((screen_w, screen_h)) = monitor_size(&inner.window) {
            inner.last_screen.set((screen_w, screen_h));
            inner.keyboard.set_screen_height(screen_h);
        }
        let (room, panel) = inner.keyboard.heights();
        let total_h = room + panel;
        match mode {
            OskMode::Floating => {
                // 전체 화면에 고정된 투명 레이어 표면을 유지하고 내부 키보드 위젯만 여백으로 배치한다.
                // Wayland 표면 원점이 드래그 중 움직이지 않아 포인터·터치 좌표가 정확히 1:1로 따라온다.
                for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
                    inner.window.set_anchor(edge, true);
                    inner.window.set_margin(edge, 0);
                }
                inner.window.set_default_size(-1, -1);
                let (screen_w, screen_h) =
                    monitor_size(&inner.window).unwrap_or((1472, 920));
                let win_w = floating_window_width(screen_w, cfg.scale);
                let (left, top) = floating_origin(
                    screen_w,
                    screen_h,
                    win_w,
                    total_h,
                    cfg.pos_x_ratio,
                    cfg.pos_y_ratio,
                );
                inner.floating_pos.set((left, top));
                let kb = inner.keyboard.widget();
                kb.set_halign(gtk::Align::Start);
                kb.set_valign(gtk::Align::Start);
                kb.set_size_request(win_w, total_h);
                kb.set_margin_start(left);
                kb.set_margin_top(top);
            }
            OskMode::Docked | OskMode::Split => {
                let kb = inner.keyboard.widget();
                kb.set_halign(gtk::Align::Fill);
                kb.set_valign(gtk::Align::Fill);
                kb.set_margin_start(0);
                kb.set_margin_top(0);
                inner.window.set_anchor(Edge::Top, false);
                inner.window.set_anchor(Edge::Bottom, true);
                inner.window.set_anchor(Edge::Left, true);
                inner.window.set_anchor(Edge::Right, true);
                for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
                    inner.window.set_margin(edge, 0);
                }
                kb.set_size_request(-1, total_h);
                inner.window.set_default_size(-1, total_h);
            }
        }
        inner
            .compositor
            .set_presentation(mode, mode == OskMode::Docked);
        inner.keyboard.reflow_candidates();
        self.apply_input_region();
        if inner.keyboard.is_revealed() {
            let (fill, centered) = insets_for(mode, panel);
            set_insets(fill, centered);
        }
    }

    /// 창의 입력 영역을 판으로 줄인다. 키보드가 들어가는 동안은 비워, 컴포지터가 창 자리를 바로 돌려준다.
    /// 화면 회전 등으로 모니터 크기가 바뀌면 레이아웃 콜백 밖(idle)에서 플로팅 위치를 새 화면 비율에 맞게 다시 클램프한다
    fn clip_input(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.window.connect_realize(move |window| {
            let Some(surface) = window.surface() else {
                return;
            };
            let display = WidgetExt::display(window);
            if let Some(monitor) = display
                .monitor_at_surface(&surface)
                .or_else(|| display.monitors().item(0).and_downcast::<gdk::Monitor>())
            {
                let weak_rot = weak.clone();
                monitor.connect_geometry_notify(move |_| {
                    if let Some(inner) = weak_rot.upgrade() {
                        Osk(inner).schedule_presentation();
                    }
                });
            }
            let weak = weak.clone();
            // GTK가 크기를 바꾸면 입력 영역을 다시 정한다
            surface.connect_layout(move |_, _, _| {
                if let Some(inner) = weak.upgrade() {
                    let osk = Osk(inner);
                    if let Some(size) = monitor_size(&osk.0.window)
                        && size != osk.0.last_screen.get()
                    {
                        osk.schedule_presentation();
                    } else {
                        osk.0.keyboard.reflow_candidates();
                        osk.apply_input_region();
                    }
                }
            });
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
            let (base_x, base_y, target_w) = if mode == OskMode::Floating {
                let (left, top) = inner.floating_pos.get();
                let kb_w = inner.keyboard.widget().width();
                let w = if kb_w > 0 {
                    kb_w
                } else {
                    monitor_size(&inner.window)
                        .map(|(sw, _)| floating_window_width(sw, inner.config.get().scale))
                        .unwrap_or(0)
                };
                (dx.floor() as i32 + left, dy.floor() as i32 + top, w)
            } else {
                (dx.floor() as i32, dy.floor() as i32, inner.window.width())
            };
            for (x, y, w, h) in input_rects(
                mode,
                base_x,
                base_y,
                room,
                target_w,
                panel,
                inner.keyboard.split_gap_ratios(),
                inner.keyboard.is_candidates_expanded(),
                inner.keyboard.candidate_sheet_top(),
            ) {
                let _ = region.union_rectangle(&gtk::cairo::RectangleInt::new(x, y, w, h));
            }
        }
        surface.set_input_region(Some(&region));
    }

    /// 입력 모드가 바뀌었다. 그사이 쌓인 글 입력 상태를 먼저 처리해 지금 글 칸이 켜졌는지 안 뒤에 정한다
    fn mode_changed(&self, mode: InputMode) {
        self.read_text_input();
        self.decide(|rules| rules.mode(mode));
        self.read_every(match mode {
            InputMode::Touch => READ_TOUCH,
            InputMode::Pointer => READ_POINTER,
        });
    }

    /// 컴포지터가 알린 글 입력 소식을 받은 차례로 규칙에 넣는다 (꺼졌다 바로 켜지면 숨기려던 것을 그만둔다)
    fn read_text_input(&self) {
        let mut dirty_quick_paste = false;
        for event in self.0.compositor.take_text_input() {
            match event {
                TextInputEvent::Changed(active) => {
                    // 입력 칸 전환 시 진행 중인 터치 제스처·후보 상태를 초기화한다.
                    // 비활성 시 빠른 붙여넣기 권한과 preedit 상태를 즉시 fail-closed로 내린다.
                    self.0.text_input_active.set(active);
                    self.0.keyboard.reset_gestures();
                    self.0.has_candidates.set(false);
                    if !active {
                        self.0.compositor_quick_paste_eligible.set(false);
                        self.0.quick_paste_generation.set(0);
                        self.0.has_preedit.set(false);
                        self.0.keyboard.set_preedit_active(false);
                        self.0.pending_quick_paste.set(None);
                        self.0.keyboard.set_quick_paste(None);
                    }
                    self.decide(|rules| rules.text_input(active));
                    dirty_quick_paste = true;
                }
                TextInputEvent::Tapped => {
                    self.0.keyboard.reset_gestures();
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
                TextInputEvent::EdgePull { .. }
                | TextInputEvent::GripHint(_)
                | TextInputEvent::InputDeviceHint { .. }
                | TextInputEvent::CursorRect(_)
                | TextInputEvent::FocusContext { .. } => {}
            }
        }
        if dirty_quick_paste {
            self.sync_quick_paste();
        }
    }

    /// 키보드가 들어간 뒤에 늦게 온 후보는 버린다. 입력기가 후보 창에 다시 그린다
    fn offer(&self, candidates: Candidates) {
        if self.0.keyboard.is_revealed() {
            let has = !candidates.texts.is_empty();
            self.0.has_candidates.set(has);
            self.0.keyboard.set_candidates(candidates);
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
                inner.clipboard.locked(),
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
                inner.clipboard.locked(),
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
        // pick_for_quick_paste()는 고유 선택 토큰 MIME을 싣고 컴포지터 roundtrip 후에도 소스가
        // 취소·대체되지 않았는지 확인한 뒤 토큰을 돌려준다.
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

    /// 규칙에 따라 띄우거나 숨긴다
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
        // 암호 칸에서는 fcitx5가 영문 배열을 쓴다. 메뉴 막대가 다음에 읽을 때(0.4초)를 기다리지 않는다
        inner.sources.refresh();
        if !inner.window.is_visible() {
            inner.window.present();
        }
        if !inner.keyboard.is_revealed() {
            inner.keyboard.reveal();
            inner.compositor.show_candidates(true);
            self.read_every(READ_TYPING);
        }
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
        inner.has_candidates.set(false);
        inner.pending_quick_paste.set(None);
        inner.keyboard.set_quick_paste(None);
        self.notify_visibility(false);
        if !inner.keyboard.is_revealed() {
            return;
        }
        inner.keyboard.conceal();
        inner.compositor.show_candidates(false);
        // 포인터 모드가 되어 숨은 것이면 바로 뒤에 mode_changed가 더 늦춘다
        self.read_every(READ_TOUCH);
        self.apply_input_region();
        set_insets(0, 0);
    }
}

fn cancel(timer: &RefCell<Option<glib::SourceId>>) {
    if let Some(timer) = timer.take() {
        timer.remove();
    }
}

/// 지금 입력 소스 다음의 입력 소스 (지구본 키)
fn next_source(sources: &InputSources) -> Option<String> {
    let list = sources.sources();
    let current = sources.current()?;
    let index = list.iter().position(|source| source.id == current.id)?;
    list.get((index + 1) % list.len())
        .map(|source| source.id.clone())
}

/// 키보드가 뜰 화면의 크기 (논리 픽셀)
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

/// 셸의 창이 키보드를 피하는 법
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Avoid {
    /// 화면 가운데의 창(관리자 인증 창, Wi-Fi 암호 창): 키보드가 뜨면 키보드 바로 위로 올라간다
    Centered,
    /// 화면을 채우는 창(모든 앱): 키보드 위까지만 채운다
    Fill,
}

/// 키보드가 차지한 높이와 키보드를 피하는 셸 창 (Fill과 Centered를 따로 둔다)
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

/// 이 창이 키보드를 피하게 한다. 컴포지터는 앱 창의 자리만 줄이고, 셸의 레이어 창은 셸이 옮긴다. 가운데의 창은
/// 키보드를 덮지도 키보드에 가리지도 않아야 사람이 암호를 칠 수 있다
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

/// 레이어 창의 자리. 키보드가 뜨면 가운데의 창은 아래에 붙여 키보드 위로 올리고(배타 영역을 보지 않아야 Dock 자리를
/// 덮은 키보드 바로 위다), 들어가면 다시 가운데에 둔다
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
    fn shell_windows_move_above_the_keyboard_and_back() {
        // 키보드(단축 줄이 있는 판 328px)가 뜨면 가운데의 창은 키보드 위 16px에, 모든 앱은 키보드 위까지
        assert_eq!(
            placement(Avoid::Centered, 328),
            Placement::Raised { bottom: 344 }
        );
        assert_eq!(placement(Avoid::Fill, 328), Placement::Fill { bottom: 328 });
        // 들어가면 다시 가운데, 화면 끝까지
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
    fn default_config_is_floating_and_roundtrips_via_toml() {
        let dir = std::env::temp_dir().join(format!("buntos-osk-test-{}", std::process::id()));
        let path = dir.join("osk.toml");
        let _ = fs::remove_dir_all(&dir);

        let default = OskConfig::load_from(&path);
        assert_eq!(default.mode, SavedMode::Floating);
        assert!((default.scale - 1.0).abs() < 1e-6);

        let custom = OskConfig {
            mode: SavedMode::Split,
            scale: 1.2,
            pos_x_ratio: 0.25,
            pos_y_ratio: 0.80,
        };
        custom.save_to(&path).unwrap();
        let loaded = OskConfig::load_from(&path);
        assert_eq!(loaded, custom);

        // 범위 밖 값과 깨진 값은 안전하게 클램프된다
        fs::write(
            &path,
            "mode = \"floating\"\nscale = 9.9\npos_x_ratio = -0.5\npos_y_ratio = 2.0\n",
        )
        .unwrap();
        let clamped = OskConfig::load_from(&path);
        assert_eq!(clamped.scale, bunt_keyboard::MAX_SCALE);
        assert_eq!(clamped.pos_x_ratio, 0.0);
        assert_eq!(clamped.pos_y_ratio, 1.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn floating_geometry_clamps_safely_across_landscape_and_portrait_rotation() {
        // TB375FC 가로(1472x920) -> 세로(920x1472) 회전
        let win_w_land = floating_window_width(1472, 1.0);
        let (left_l, top_l) = floating_origin(1472, 920, win_w_land, 404, 1.0, 1.0);
        assert!(left_l + win_w_land <= 1472 - FLOATING_MARGIN_X);
        assert!(top_l + 404 <= 920 - FLOATING_MARGIN_BOTTOM);

        let (xr, yr) = origin_to_ratios(1472, 920, win_w_land, 404, left_l, top_l);
        assert!((xr - 1.0).abs() < 1e-6);
        assert!((yr - 1.0).abs() < 1e-6);

        let win_w_port = floating_window_width(920, 1.35);
        let (left_p, top_p) = floating_origin(920, 1472, win_w_port, 480, xr, yr);
        assert!(left_p >= FLOATING_MARGIN_X);
        assert!(left_p + win_w_port <= 920 - FLOATING_MARGIN_X);
        assert!(top_p >= FLOATING_MARGIN_TOP);
        assert!(top_p + 480 <= 1472 - FLOATING_MARGIN_BOTTOM);
    }

    #[test]
    fn split_mode_input_region_excludes_center_corridor() {
        let gap = Some((22.0 / 64.0, 38.0 / 64.0));
        let rects = input_rects(OskMode::Split, 0, 0, 12, 1472, 360, gap, false, 88);
        assert_eq!(rects.len(), 2);
        let (lx, ly, lw, lh) = rects[0];
        let (rx, ry, rw, rh) = rects[1];
        assert_eq!((lx, ly, lh), (0, 12, 360));
        assert_eq!((ry, rh), (12, 360));
        assert_eq!(lw, 506);
        assert_eq!(rx, 874);
        assert_eq!(rw, 1472 - 874);
        // 가운데 368px 구간(506..874)은 입력 영역에서 완전히 제외되어 아래 앱으로 통과한다
        assert!(rx - (lx + lw) == 368);

        // 후보 펼침 판이 열리면 상단 도구·단축 줄(88px)의 투명 중앙 틈은 그대로 통과시키고,
        // 실제 후보 판이 덮는 글자판 영역(y=12+88..372)만 전체 폭을 받는다
        let expanded = input_rects(OskMode::Split, 0, 0, 12, 1472, 360, gap, true, 88);
        assert_eq!(
            expanded,
            vec![
                (0, 12, 506, 88),
                (874, 12, 1472 - 874, 88),
                (0, 100, 1472, 272),
            ]
        );

        // Floating/Docked 모드는 단일 사각형
        let docked = input_rects(OskMode::Docked, 0, 0, 20, 1472, 360, None, false, 88);
        assert_eq!(docked, vec![(0, 20, 1472, 360)]);
    }

    #[test]
    fn floating_drag_uses_cumulative_offset_from_drag_start_without_compounding() {
        let start = (200, 300);
        // 같은 누적 오프셋을 반복 적용해도 좌표가 가속·이탈하지 않는다
        let p1 = apply_floating_drag(start, 40.0, -25.0, 900, 500);
        let p2 = apply_floating_drag(start, 40.0, -25.0, 900, 500);
        assert_eq!(p1, (240, 275));
        assert_eq!(p1, p2);
        // 화면 경계 밖으로 나가지 않도록 안전 클램프
        assert_eq!(
            apply_floating_drag(start, -999.0, 999.0, 900, 500),
            (FLOATING_MARGIN_X, 500)
        );
        assert_eq!(apply_floating_drag(start, f64::NAN, 10.0, 900, 500), start);
    }

    #[test]
    fn mode_cycles_floating_docked_split_floating() {
        assert_eq!(next_mode(OskMode::Floating), OskMode::Docked);
        assert_eq!(next_mode(OskMode::Docked), OskMode::Split);
        assert_eq!(next_mode(OskMode::Split), OskMode::Floating);
    }

    #[test]
    fn resized_scale_uses_cumulative_offset_without_runaway_or_nan() {
        let s1 = compute_resized_scale(1.0, 1472, 100.0, 0.0);
        let s2 = compute_resized_scale(1.0, 1472, 100.0, 0.0);
        assert_eq!(s1, s2);
        assert!(s1 > 1.0 && s1 < 1.2);
        assert_eq!(compute_resized_scale(1.0, 1472, f64::NAN, 0.0), 1.0);
        assert_eq!(compute_resized_scale(1.0, 1472, 5000.0, 0.0), bunt_keyboard::MAX_SCALE);
        assert_eq!(compute_resized_scale(1.0, 1472, -5000.0, 0.0), bunt_keyboard::MIN_SCALE);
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
        let terminal = Some(Commands {
            cut: false,
            copy: true,
            paste: true,
        });
        // 활성 일반 텍스트 칸 + 컴포지터 명시적 허용 + 클립보드 활성 + 미잠금 + 후보/preedit 없음 + 텍스트 항목 -> 허용
        assert!(quick_paste_eligible(true, true, normal, true, false, false, false, true));
        // 글 입력 비활성 / 컴포지터 미승인(미분류·v2) / edit_commands 미수신 -> 차단 (fail-closed)
        assert!(!quick_paste_eligible(false, true, normal, true, false, false, false, true));
        assert!(!quick_paste_eligible(true, false, normal, true, false, false, false, true));
        assert!(!quick_paste_eligible(true, true, None, true, false, false, false, true));
        // 암호 칸 / 터미널 -> 차단
        assert!(!quick_paste_eligible(true, true, password, true, false, false, false, true));
        assert!(!quick_paste_eligible(true, true, terminal, true, false, false, false, true));
        // 클립보드 기록 비활성 / 화면 잠금 / IME 후보 / IME preedit 조합 중 / 이미지·파일 항목 -> 차단
        assert!(!quick_paste_eligible(true, true, normal, false, false, false, false, true));
        assert!(!quick_paste_eligible(true, true, normal, true, true, false, false, true));
        assert!(!quick_paste_eligible(true, true, normal, true, false, true, false, true));
        assert!(!quick_paste_eligible(true, true, normal, true, false, false, true, true));
        assert!(!quick_paste_eligible(true, true, normal, true, false, false, false, false));
    }

    #[test]
    fn quick_paste_chip_formats_single_line_and_truncates_utf8_safely() {
        assert_eq!(format_quick_paste_chip("  \n\t ", 18), None);
        assert_eq!(
            format_quick_paste_chip("hello\n  world\u{7}", 18).as_deref(),
            Some("📋 hello world")
        );
        // 양방향 서식 문자(U+061C 포함)·제로 폭 문자는 제거된다
        assert_eq!(
            format_quick_paste_chip("\u{202E}\u{061C}abc\u{200B}def\u{FEFF}\u{00AD}", 18).as_deref(),
            Some("📋 abcdef")
        );
        let cjk = "这是一段很长的剪贴板测试文本内容用于验证截断";
        let formatted = format_quick_paste_chip(cjk, 8).unwrap();
        assert!(formatted.starts_with("📋 "));
        assert!(formatted.ends_with('…'));
        // "📋 " (2 chars) + 7 CJK chars + "…" (1 char) = 10 chars total
        assert_eq!(formatted.chars().count(), 10);
    }
}

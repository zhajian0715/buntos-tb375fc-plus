// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 터치 화면 입력 (wl_touch). 입력 모드(포인터·터치, 설계안 5.1)와 상관없이 늘 받는다.
//!
//! - seat의 터치는 터치 화면이 붙어 있는 동안만 연다(wlroots·Mutter·KWin과 같다). 터치 화면이 없는데 seat이 터치를 알리면
//!   앱이 터치 화면이 있다고 본다(GTK가 터치 장치를 만들고, 브라우저는 웹 페이지에 터치를 알릴 수 있다).
//! - 손가락마다 누른 자리 아래의 표면(창, 레이어 표면, 팝업, 잠금 화면)에 보낸다. 표면은 포인터와 같은 길로 찾는다
//!   (state.rs의 surface_under: 숨은 막대는 건너뛰고 미끄러지는 막대는 옮긴 자리로 보며, 잠긴 동안은 잠금 표면뿐이다).
//!   smithay의 기본 그랩은 첫 손가락이 누른 표면에 뒤의 손가락도 보내지만, 여기서는 손가락마다 따로 둔다(PerSlotGrab).
//! - 누르면 포인터로 누를 때와 같이 키보드 포커스를 준다(input.rs의 focus_at). 열린 팝업 메뉴 밖을 누르면 메뉴를 닫는다.
//! - 앱이 손가락으로 누른 serial로 창 옮기기·크기 조절을 청하면 그 손가락의 터치 그랩이 받는다(grabs.rs).
//! - ⇧⌘4·⇧⌘5의 영역 고르기와 창 고르기는 손가락 하나를 왼쪽 단추처럼 받는다(screenshot.rs).
//! - 숨은 메뉴 막대는 위 가장자리에서 아래로, 숨은 Dock은 아래 가장자리에서 위로 밀어 꺼낸다(EdgeSwipe, iPadOS 26과
//!   같다). 제스처로 잡은 손가락은 받던 앱에서 거둔다(wl_touch.cancel). 꺼낸 막대는 그 막대 밖을 누르거나, 막대를 누른
//!   손가락을 떼거나, 포인터를 움직일 때까지 둔다(iPadOS의 Dock처럼 손을 떼도 남는다).

use std::time::{Duration, Instant};

use smithay::{
    backend::input::{AbsolutePositionEvent, Event, InputBackend, TouchEvent, TouchSlot},
    desktop::{PopupGrab, PopupUngrabStrategy, WindowSurfaceType, layer_map_for_output},
    input::{
        Seat, SeatHandler,
        pointer::MotionEvent as PointerMotionEvent,
        touch::{
            DownEvent, GrabStartData, MotionEvent, OrientationEvent, ShapeEvent, TouchGrab,
            TouchHandle, TouchInnerHandle, TouchTarget, UpEvent,
        },
    },
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{
        IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Serial, Size, Transform,
    },
    wayland::shell::xdg::ToplevelSurface,
};

use crate::{
    grabs::{ResizeEdges, TouchMoveSurfaceGrab, TouchResizeSurfaceGrab},
    panels::Bar,
    state::BuntState,
};

/// 마지막 손가락을 뗀 뒤 포인터를 앱에서 빼내기까지 (pointer_leaves_after_touch). 앱이 떼기와 그 뒤의 호환 마우스
/// 이벤트를 처리할 틈이다
const POINTER_LEAVE_DELAY: Duration = Duration::from_millis(300);

/// 가장자리 스와이프가 시작하는 띠의 두께 (논리 픽셀). iPadOS가 시스템 제스처 몫으로 앱에 비워 두게 하는 안전 영역과
/// 같다: 아래는 홈 표시기 20pt, 위는 상태 막대 24pt(Face ID iPad Pro의 safeAreaInsets). GNOME Shell의 가장자리
/// 끌기(edgeDragAction.js)도 20px이다
const BOTTOM_BAND: f64 = 20.0;
const TOP_BAND: f64 = 24.0;
/// 누른 자리에서 이만큼 안쪽으로 밀면 막대를 꺼낸다. iPadOS는 짧게 밀어 Dock·메뉴 막대를 꺼내고 길거나 빠르게 밀면 다른
/// 화면(앱 전환기, 알림 센터)으로 가므로 짧게 둔다: HIG의 가장 작은 누를 영역(44pt) 하나. GNOME Shell은 80px이다
const SWIPE_DISTANCE: f64 = 44.0;
/// 손가락이 이보다 덜 움직였으면 아직 끌기가 아니다 (iOS 스크롤이 움직이기 시작하는 거리로 알려진 약 10pt. Apple 문서는
/// 없다. Android의 touch slop은 8dp)
const SLOP: f64 = 10.0;
/// 문턱을 넘은 뒤 평균 빠르기가 이 이상(논리 픽셀/ms)이면 거리가 모자라도 꺼낸다(튕기기). 아래 띠(20px)를 40ms에 지나는
/// 빠르기로, 천천히 끄는 손가락(0.1~0.2px/ms)과 튕기는 손가락(1px/ms 넘게) 사이다. Apple은 값을 밝히지 않아 고른 값이다
const SWIPE_VELOCITY: f64 = 0.5;
/// 가장자리에서 문턱만큼 움직이지 않고 이만큼 누르고 있으면 앱의 길게 누르기로 둔다
/// (UILongPressGestureRecognizer의 기본 minimumPressDuration 0.5초)
const REST_LIMIT_MS: u32 = 500;

/// 기기에 붙은 화면의 커넥터 이름 앞부분 (udev.rs가 `<커넥터 종류>-<번호>`로 이름 짓는다)
const BUILTIN_CONNECTORS: [&str; 3] = ["eDP-", "DSI-", "LVDS-"];

/// 회전하기 전(패널 본디 방향)의 화면 크기. 터치 패널은 디스플레이 패널에 붙어 있어 장치 좌표가 이 방향이다
pub fn native_size(transform: Transform, logical: Size<i32, Logical>) -> Size<i32, Logical> {
    transform.invert().transform_size(logical)
}

/// 패널 본디 방향의 자리(`device`: 장치 좌표를 native_size로 늘인 것)를 화면 `output`(전역 논리 좌표)의 자리로 바꾼다.
/// 화면을 돌려 쓰면(`transform`) 손가락이 닿은 곳이 돌린 화면에서 보이는 곳이 된다(smithay anvil의 터치와 같은 셈).
/// 장치가 범위를 조금 넘는 값을 알려도 화면 안에 둔다
pub fn to_global(
    device: Point<f64, Logical>,
    transform: Transform,
    output: Rectangle<i32, Logical>,
) -> Point<f64, Logical> {
    let native = native_size(transform, output.size).to_f64();
    let local = transform.transform_point_in(device, &native);
    // 포인터(input.rs의 clamp_to_outputs)처럼 마지막 픽셀까지. 크기가 없는 화면에서도 범위가 뒤집히지 않게 한다
    let x = local.x.clamp(0.0, f64::from(output.size.w - 1).max(0.0));
    let y = local.y.clamp(0.0, f64::from(output.size.h - 1).max(0.0));
    Point::from((x, y)) + output.loc.to_f64()
}

/// 화면의 물리 픽셀 크기 (보이는 방향)
fn visible_pixels(output: &Output) -> Option<Size<i32, Physical>> {
    let mode = output.current_mode()?;
    Some(output.current_transform().transform_size(mode.size))
}

/// 기기에 붙은 화면(eDP, DSI, LVDS)인지
fn is_builtin(name: &str) -> bool {
    BUILTIN_CONNECTORS
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// 한 손가락이 화면 가장자리에서 숨은 막대 쪽으로 미는지 알아본다
#[derive(Clone, Copy, Debug)]
pub struct EdgeSwipe {
    /// 꺼낼 막대: 위 가장자리는 메뉴 막대, 아래 가장자리는 Dock
    pub bar: Bar,
    pub slot: TouchSlot,
    start: Point<f64, Logical>,
    /// 누른 장치 시각 (ms)
    started_at: u32,
    /// 문턱(SLOP)보다 안쪽으로 밀었다
    moved: bool,
}

/// 가장자리 스와이프를 알아본 결과
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Swipe {
    /// 아직 모른다. 그동안 손가락은 앱이 받는다
    Undecided,
    /// 막대를 꺼낸다. 손가락을 앱에서 거둔다
    Recognized,
    /// 스와이프가 아니다. 그 손가락은 끝까지 앱의 것이다
    Failed,
}

impl EdgeSwipe {
    /// `pos`(전역 좌표)를 누른 손가락이 숨은 막대(`hidden`이 참)의 가장자리 띠 안이면 알아보기를 시작한다. `screen`은
    /// 막대가 놓인 화면이다. 화면이 작아 두 띠가 겹치면 위(메뉴 막대)가 먼저다
    pub fn begin(
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        time: u32,
        screen: Rectangle<i32, Logical>,
        hidden: impl Fn(Bar) -> bool,
    ) -> Option<Self> {
        let screen = screen.to_f64();
        if !screen.contains(pos) {
            return None;
        }
        let bottom = screen.loc.y + screen.size.h;
        let bar = if pos.y < screen.loc.y + TOP_BAND && hidden(Bar::MenuBar) {
            Bar::MenuBar
        } else if pos.y >= bottom - BOTTOM_BAND && hidden(Bar::Dock) {
            Bar::Dock
        } else {
            return None;
        };
        Some(Self {
            bar,
            slot,
            start: pos,
            started_at: time,
            moved: false,
        })
    }

    /// 손가락이 장치 시각 `time`(ms)에 `pos`로 왔다. 장치 시각은 u32로 돌아 넘치므로 그 차이로 잰다
    pub fn update(&mut self, pos: Point<f64, Logical>, time: u32) -> Swipe {
        let inward = match self.bar {
            Bar::MenuBar => pos.y - self.start.y,
            Bar::Dock => self.start.y - pos.y,
        };
        let sideways = (pos.x - self.start.x).abs();
        let elapsed = time.wrapping_sub(self.started_at);
        // 가장자리를 따라 옆으로 끌거나(앱의 가로 스크롤) 가장자리 쪽으로 되돌아 나갔다
        if (sideways > SLOP && sideways > inward) || inward < -SLOP {
            return Swipe::Failed;
        }
        // 문턱을 넘기 전에 길게 눌렀다. 그사이 앱이 길게 누르기를 알아봤을 수 있다
        if !self.moved && elapsed >= REST_LIMIT_MS {
            return Swipe::Failed;
        }
        if inward >= SLOP {
            self.moved = true;
        }
        if inward >= SWIPE_DISTANCE {
            return Swipe::Recognized;
        }
        if self.moved && elapsed > 0 && inward / f64::from(elapsed) >= SWIPE_VELOCITY {
            return Swipe::Recognized;
        }
        Swipe::Undecided
    }
}

/// 좌우 가장자리 안쪽 당기기 제스처의 시작 띠 너비 (논리 픽셀, ~4.1mm)
/// 좌우 가장자리 당기기 제스처의 물리 치수 기준 (mm, mm/ms)
const SIDE_EDGE_BAND_MM: f64 = 4.0;
const SIDE_SHORT_PULL_MM: f64 = 10.0;
const SIDE_LONG_PULL_MM: f64 = 24.0;
const SIDE_SWIPE_VELOCITY_MM_PER_MS: f64 = 0.09;
/// 물리 크기 미보고 시 기본 폴백 논리 픽셀
const SIDE_EDGE_BAND: f64 = 22.0;
/// 좌우 가장자리 당기기 제스처가 허용되는 세로 시작 비율 (상단 45%는 앱에 양보, 하단 55%만 허용)
const SIDE_EDGE_TOP_FRACTION: f64 = 0.45;
/// 긴 당기기(방사형 퀵 런처)로 승격되는 안쪽 이동 거리 폴백 (논리 픽셀, ~25mm)
const SIDE_LONG_PULL_DISTANCE: f64 = 135.0;

/// 화면 논리 너비와 물리 너비(mm)로부터 가장자리 인식 띠·짧은 당기기·긴 당기기·속도 임계값(논리 px, px/ms)을 계산한다.
pub(crate) fn side_edge_thresholds_px(
    screen_w_logical: i32,
    physical_width_mm: i32,
) -> (f64, f64, f64, f64) {
    if screen_w_logical > 0 && physical_width_mm > 0 {
        let px_per_mm = f64::from(screen_w_logical) / f64::from(physical_width_mm);
        let edge_band = (SIDE_EDGE_BAND_MM * px_per_mm).clamp(16.0, 36.0);
        let short_pull = (SIDE_SHORT_PULL_MM * px_per_mm).clamp(40.0, 90.0);
        let long_pull = (SIDE_LONG_PULL_MM * px_per_mm).clamp(96.0, 210.0);
        let velocity = (SIDE_SWIPE_VELOCITY_MM_PER_MS * px_per_mm).clamp(0.35, 0.90);
        (edge_band, short_pull, long_pull, velocity)
    } else {
        (
            SIDE_EDGE_BAND,
            SWIPE_DISTANCE,
            SIDE_LONG_PULL_DISTANCE,
            SWIPE_VELOCITY,
        )
    }
}

/// 화면 하단 55% 좌우 가장자리에서 안쪽으로 당기는 제스처 상태 기계
#[derive(Clone, Copy, Debug)]
pub(crate) struct SideEdgePull {
    pub side: crate::osk::SideEdge,
    pub slot: TouchSlot,
    start: Point<f64, Logical>,
    started_at: u32,
    short_pull_px: f64,
    long_pull_px: f64,
    velocity_px_per_ms: f64,
    moved: bool,
    claimed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SidePullVerdict {
    Undecided,
    RecognizedShort,
    RecognizedLong,
    Failed,
}

impl SideEdgePull {
    /// 하단 55% 좌우 가장자리 띠 안에서 눌렸을 때만 추적을 시작한다 (하단 Dock 띠는 제외, 기본 논리 px 폴백)
    #[allow(dead_code)]
    pub fn begin(
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        time: u32,
        screen: Rectangle<i32, Logical>,
    ) -> Option<Self> {
        Self::begin_with_physical_width(slot, pos, time, screen, 0)
    }

    /// 출력의 물리 너비(mm)를 반영해 DPI 배율과 무관하게 일정한 물리 거리(mm)로 가장자리 당기기를 인식한다.
    pub fn begin_with_physical_width(
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        time: u32,
        screen: Rectangle<i32, Logical>,
        physical_width_mm: i32,
    ) -> Option<Self> {
        let (edge_band_px, short_pull_px, long_pull_px, velocity_px_per_ms) =
            side_edge_thresholds_px(screen.size.w, physical_width_mm);
        let screen = screen.to_f64();
        if !screen.contains(pos) {
            return None;
        }
        let top_guard = screen.loc.y + screen.size.h * SIDE_EDGE_TOP_FRACTION;
        let bottom_guard = screen.loc.y + screen.size.h - BOTTOM_BAND;
        if pos.y < top_guard || pos.y >= bottom_guard {
            return None;
        }
        let right = screen.loc.x + screen.size.w;
        let side = if pos.x < screen.loc.x + edge_band_px {
            crate::osk::SideEdge::Left
        } else if pos.x >= right - edge_band_px {
            crate::osk::SideEdge::Right
        } else {
            return None;
        };
        Some(Self {
            side,
            slot,
            start: pos,
            started_at: time,
            short_pull_px,
            long_pull_px,
            velocity_px_per_ms,
            moved: false,
            claimed: false,
        })
    }

    fn inward_distance(&self, pos: Point<f64, Logical>) -> f64 {
        match self.side {
            crate::osk::SideEdge::Left => pos.x - self.start.x,
            crate::osk::SideEdge::Right => self.start.x - pos.x,
        }
    }

    pub fn update(&mut self, pos: Point<f64, Logical>, time: u32) -> SidePullVerdict {
        let inward = self.inward_distance(pos);
        if self.claimed {
            if inward >= self.long_pull_px {
                return SidePullVerdict::RecognizedLong;
            }
            return SidePullVerdict::Undecided;
        }
        let sideways = (pos.y - self.start.y).abs();
        let elapsed = time.wrapping_sub(self.started_at);
        if (sideways > SLOP && sideways > inward) || inward < -SLOP {
            return SidePullVerdict::Failed;
        }
        if !self.moved && elapsed >= REST_LIMIT_MS {
            return SidePullVerdict::Failed;
        }
        if inward >= SLOP {
            self.moved = true;
        }
        if inward >= self.long_pull_px {
            self.claimed = true;
            return SidePullVerdict::RecognizedLong;
        }
        if inward >= self.short_pull_px
            || (self.moved
                && elapsed > 0
                && inward / f64::from(elapsed) >= self.velocity_px_per_ms)
        {
            self.claimed = true;
            return SidePullVerdict::RecognizedShort;
        }
        SidePullVerdict::Undecided
    }

    pub fn start_y_px(&self) -> i32 {
        self.start.y.round() as i32
    }
}

/// 화면 너비 대비 최근 터치 분포로 1단계 파지 방향을 추정한다 (외곽 32% 기준)
fn classify_grip_side(
    screen: Rectangle<i32, Logical>,
    points: &[Point<f64, Logical>],
) -> Option<crate::osk::GripSide> {
    if screen.size.w <= 0 || points.is_empty() {
        return None;
    }
    let left_edge = f64::from(screen.loc.x);
    let width = f64::from(screen.size.w);
    let mut left_outer = false;
    let mut right_outer = false;
    for p in points {
        let frac = (p.x - left_edge) / width;
        if frac <= 0.32 {
            left_outer = true;
        } else if frac >= 0.68 {
            right_outer = true;
        }
    }
    match (left_outer, right_outer) {
        (true, true) => Some(crate::osk::GripSide::Both),
        (true, false) => Some(crate::osk::GripSide::Left),
        (false, true) => Some(crate::osk::GripSide::Right),
        (false, false) => None,
    }
}

/// 한 VBlank 구간에 몰려 들어온 원시 터치 표본을 담는 고정 크기 이력 (힙 할당 없음)
const RESAMPLE_HISTORY_CAP: usize = 8;
/// VBlank 주기에 맞춘 인과 선형 보간 지연의 하한·상한 (120Hz 8.333ms 기준 6.249ms, 60Hz에서는 8ms로 제한)
const MIN_RESAMPLE_LATENCY_US: u64 = 2_000;
const MAX_RESAMPLE_LATENCY_US: u64 = 8_000;
/// libinput 장치 시각이 살짝 뒤집힐 때 허용하는 지터 범위(50ms). 이보다 크게 되감기면 새 구간으로 다시 잡는다
const BACKWARD_CLOCK_JITTER_MAX_US: u64 = 50_000;
/// 논리 픽셀 자리 변화로 치는 최소 차이 (같은 자리의 중복 wl_touch.motion 방지)
const POSITION_EPSILON: f64 = 1e-4;

fn resample_latency_us(interval: Duration) -> u64 {
    let interval_us = u64::try_from(interval.as_micros()).unwrap_or(8_333);
    (interval_us.saturating_mul(3) / 4).clamp(MIN_RESAMPLE_LATENCY_US, MAX_RESAMPLE_LATENCY_US)
}

/// u32 밀리초 장치 시각(49.7일마다 순환)이 이전 전송 시각보다 뒤로 가지 않게 지킨다
fn monotonic_time_ms(prev_ms: u32, candidate_ms: u32) -> u32 {
    if candidate_ms.wrapping_sub(prev_ms) < (1u32 << 31) {
        candidate_ms
    } else {
        prev_ms
    }
}

fn points_differ(a: Point<f64, Logical>, b: Point<f64, Logical>) -> bool {
    (a.x - b.x).abs() > POSITION_EPSILON || (a.y - b.y).abs() > POSITION_EPSILON
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TouchSample {
    pos: Point<f64, Logical>,
    hw_us: u64,
}

/// 터치 장치 좌표를 전역 논리 좌표로 옮길 때 쓰는 화면 배치 스냅샷. 회전·크기 변경·출력 분리·미러 전환이
/// 제스처 도중에 일어나면 이전 좌표계에 쌓인 보간 표본을 비워 서로 다른 좌표계 사이를 섞어 보간하지 않게 한다
#[derive(Clone, Debug, PartialEq, Eq)]
struct TouchMapping {
    output: Output,
    geo: Rectangle<i32, Logical>,
    transform: Transform,
    mirror_source: Option<(Output, Size<i32, Physical>, Size<i32, Physical>)>,
}

/// 단일 손가락 연속 스크롤의 VBlank 정렬 인과(causal) 선형 리샘플러.
///
/// SPI 터치 컨트롤러(NT36532 등)의 비동기 보고 주기와 120Hz 디스플레이 VBlank 사이의 맥놀이(한 프레임 0패킷, 다음 프레임
/// 2패킷)를 `tick_hw_us - latency_us` 시점의 조각별 선형 보간으로 평탄화한다. 미래 외삽(extrapolation)을 하지 않으므로
/// 손가락이 급정지해도 오버슈트나 떼기 직전 역방향 튕김이 절대 일어나지 않는다.
#[derive(Debug)]
struct TouchResampler {
    slot: TouchSlot,
    samples: [TouchSample; RESAMPLE_HISTORY_CAP],
    len: usize,
    emitted_hw_us: u64,
    emitted_pos: Point<f64, Logical>,
    emitted_time_ms: u32,
    latest_raw_hw_us: u64,
    anchor_instant: Instant,
    anchor_hw_us: u64,
    last_tick_at: Option<Instant>,
    mapping: Option<TouchMapping>,
}

impl TouchResampler {
    fn new(
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        hw_us: u64,
        emitted_time_ms: u32,
        now: Instant,
        mapping: Option<TouchMapping>,
    ) -> Self {
        let sample = TouchSample { pos, hw_us };
        Self {
            slot,
            samples: [sample; RESAMPLE_HISTORY_CAP],
            len: 1,
            emitted_hw_us: hw_us,
            emitted_pos: pos,
            emitted_time_ms,
            latest_raw_hw_us: hw_us,
            anchor_instant: now,
            anchor_hw_us: hw_us,
            last_tick_at: None,
            mapping,
        }
    }

    fn latest(&self) -> TouchSample {
        self.samples[self.len - 1]
    }

    fn has_pending(&self) -> bool {
        self.latest().hw_us > self.emitted_hw_us
    }

    fn mapping_matches(&self, current: Option<&TouchMapping>) -> bool {
        self.mapping.as_ref() == current
    }

    fn estimate_hw_us(&self, at: Instant) -> u64 {
        if at >= self.anchor_instant {
            let delta = u64::try_from(at.duration_since(self.anchor_instant).as_micros())
                .unwrap_or(u64::MAX);
            self.anchor_hw_us.saturating_add(delta)
        } else {
            let delta = u64::try_from(self.anchor_instant.duration_since(at).as_micros())
                .unwrap_or(u64::MAX);
            self.anchor_hw_us.saturating_sub(delta)
        }
    }

    fn prune_consumed(&mut self) {
        while self.len >= 2 && self.samples[1].hw_us <= self.emitted_hw_us {
            self.samples.copy_within(1..self.len, 0);
            self.len -= 1;
        }
    }

    /// 고정 버퍼가 가득 찼을 때 오래된 표본을 버리기 전에 이미 내보낸(emitted) 지점을
    /// 보간 시작점(samples[0])으로 재고정해, 부분 보간 뒤 오버플로우가 나도 궤적이 역전되지 않게 한다
    fn evict_for_overflow(&mut self) {
        if self.len < RESAMPLE_HISTORY_CAP {
            return;
        }
        self.samples[0] = TouchSample {
            pos: self.emitted_pos,
            hw_us: self.emitted_hw_us,
        };
        self.samples.copy_within(2..RESAMPLE_HISTORY_CAP, 1);
        self.len -= 1;
    }

    fn push_sample(&mut self, pos: Point<f64, Logical>, raw_hw_us: u64, recv_at: Instant) {
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return;
        }
        if raw_hw_us.saturating_add(BACKWARD_CLOCK_JITTER_MAX_US) < self.latest_raw_hw_us {
            // 장치 시계가 크게 되감겼으면 하드웨어 보간 기준선만 새 시계로 다시 잡되,
            // 클라이언트에 보낸 단조 시각(emitted_time_ms)은 절대 되돌리지 않는다
            let base = TouchSample {
                pos: self.emitted_pos,
                hw_us: raw_hw_us,
            };
            self.samples[0] = base;
            self.emitted_hw_us = raw_hw_us;
            self.latest_raw_hw_us = raw_hw_us;
            self.anchor_instant = recv_at;
            self.anchor_hw_us = raw_hw_us;
            if points_differ(pos, self.emitted_pos) {
                self.samples[1] = TouchSample {
                    pos,
                    hw_us: raw_hw_us.saturating_add(1),
                };
                self.len = 2;
            } else {
                self.len = 1;
            }
            return;
        }

        if raw_hw_us < self.latest_raw_hw_us {
            // 50ms 이내로 늦게 도착한 과거 표본은 버려 최신 궤적을 뒤로 되감지 않는다
            return;
        }

        if raw_hw_us == self.latest_raw_hw_us {
            // 같은 원시 시각으로 연속 도착한 패킷: 아직 내보낸 시각과 같고 자리가 달라졌으면 +1us로
            // 구분해 다음 VBlank에서 빠뜨리지 않게 하고, 이미 대기 중인 표본이면 최신 좌표로 덮어쓴다
            if self.latest().hw_us == self.emitted_hw_us {
                if points_differ(pos, self.emitted_pos) {
                    let bumped = self.latest().hw_us.saturating_add(1);
                    self.evict_for_overflow();
                    self.samples[self.len] = TouchSample {
                        pos,
                        hw_us: bumped,
                    };
                    self.len += 1;
                }
            } else {
                let latest_hw_us = self.samples[self.len - 1].hw_us;
                if self.len == 2
                    && self.samples[0].hw_us < self.emitted_hw_us
                    && self.emitted_hw_us < latest_hw_us
                {
                    self.samples[0] = TouchSample {
                        pos: self.emitted_pos,
                        hw_us: self.emitted_hw_us,
                    };
                }
                self.samples[self.len - 1].pos = pos;
            }
            return;
        }

        self.latest_raw_hw_us = raw_hw_us;
        let sample_hw_us = raw_hw_us.max(self.latest().hw_us.saturating_add(1));

        // 최소 큐 지연 기준점 갱신: 항상 estimate_hw_us(tick >= recv_at) >= sample_hw_us를 보장한다
        if recv_at >= self.anchor_instant {
            let elapsed_us = u64::try_from(recv_at.duration_since(self.anchor_instant).as_micros())
                .unwrap_or(u64::MAX);
            let predicted = self.anchor_hw_us.saturating_add(elapsed_us);
            if sample_hw_us > predicted {
                self.anchor_instant = recv_at;
                self.anchor_hw_us = sample_hw_us;
            }
        } else {
            self.anchor_instant = recv_at;
            self.anchor_hw_us = sample_hw_us;
        }

        self.prune_consumed();
        self.evict_for_overflow();
        self.samples[self.len] = TouchSample {
            pos,
            hw_us: sample_hw_us,
        };
        self.len += 1;
    }

    fn interpolate(&self, target_us: u64) -> Point<f64, Logical> {
        if target_us <= self.samples[0].hw_us {
            return self.samples[0].pos;
        }
        let latest = self.latest();
        if target_us >= latest.hw_us {
            return latest.pos;
        }
        for pair in self.samples[..self.len].windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if target_us <= b.hw_us {
                let span = b.hw_us.saturating_sub(a.hw_us);
                if span == 0 {
                    return b.pos;
                }
                let alpha = (target_us.saturating_sub(a.hw_us)) as f64 / (span as f64);
                return Point::from((
                    a.pos.x + (b.pos.x - a.pos.x) * alpha,
                    a.pos.y + (b.pos.y - a.pos.y) * alpha,
                ));
            }
        }
        latest.pos
    }

    fn sample_at_tick(
        &mut self,
        tick_at: Instant,
        interval: Duration,
    ) -> Option<(TouchSlot, Point<f64, Logical>, u32)> {
        if let Some(prev_tick) = self.last_tick_at
            && tick_at.saturating_duration_since(prev_tick) < interval / 2
        {
            return None;
        }
        self.last_tick_at = Some(tick_at);
        if !self.has_pending() {
            return None;
        }
        let now_hw_us = self.estimate_hw_us(tick_at);
        let raw_target_us = now_hw_us.saturating_sub(resample_latency_us(interval));
        if raw_target_us <= self.emitted_hw_us {
            return None;
        }
        let target_us = raw_target_us.min(self.latest().hw_us);
        let pos = self.interpolate(target_us);
        self.emitted_hw_us = target_us;
        self.prune_consumed();
        if !points_differ(pos, self.emitted_pos) {
            return None;
        }
        let time_ms = monotonic_time_ms(self.emitted_time_ms, (target_us / 1000) as u32);
        self.emitted_pos = pos;
        self.emitted_time_ms = time_ms;
        Some((self.slot, pos, time_ms))
    }

    fn take_final_unemitted(
        &mut self,
        max_time_ms: Option<u32>,
    ) -> Option<(TouchSlot, Point<f64, Logical>, u32)> {
        if !self.has_pending() {
            return None;
        }
        let latest = self.latest();
        self.emitted_hw_us = latest.hw_us;
        self.prune_consumed();
        if !points_differ(latest.pos, self.emitted_pos) {
            return None;
        }
        let mut time_ms = monotonic_time_ms(self.emitted_time_ms, (latest.hw_us / 1000) as u32);
        if let Some(cap_ms) = max_time_ms
            && cap_ms.wrapping_sub(self.emitted_time_ms) < (1u32 << 31)
            && time_ms.wrapping_sub(cap_ms) < (1u32 << 31)
            && time_ms != cap_ms
        {
            time_ms = cap_ms;
        }
        self.emitted_pos = latest.pos;
        self.emitted_time_ms = time_ms;
        Some((self.slot, latest.pos, time_ms))
    }
}

/// 손가락 하나가 가는 곳
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// 누른 자리 아래의 표면이 받는다 (아래에 아무것도 없으면 아무도 받지 않는다)
    Client,
    /// ⇧⌘4·⇧⌘5의 고르기가 받는다 (screenshot.rs)
    Screenshot,
    /// 가장자리 스와이프로 잡았다. 뗄 때까지 아무에게도 보내지 않는다
    Gesture,
    /// 받던 앱에서 거뒀다(wl_touch.cancel). 뗄 때까지 아무에게도 보내지 않는다
    Cancelled,
    /// 손가락으로 창을 옮기거나 크기를 바꾸는 동안 닿은 손가락, 잠글 때 닿아 있던 손가락. 뗄 때까지 버린다
    Ignored,
}

/// 화면에 닿아 있는 손가락
#[derive(Debug)]
struct Finger {
    slot: TouchSlot,
    /// 누른 serial. 앱이 이 serial로 창 옮기기·크기 조절(xdg_toplevel.move, resize)을 청한다
    serial: Serial,
    route: Route,
    /// 누른 자리와 지금 자리 (전역 논리 좌표)
    start: Point<f64, Logical>,
    position: Point<f64, Logical>,
    /// 누를 때 그 아래의 표면과 그 표면의 전역 자리. smithay도 손가락마다 이것을 기억해 움직임을 표면 좌표로 바꾼다
    focus: Option<(WlSurface, Point<f64, Logical>)>,
    /// smithay에 누르기를 보냈다. 떼기도 보낸다 (거둔 손가락은 smithay가 표면을 비워 아무에게도 가지 않는다)
    forwarded: bool,
    /// 누른 자리에서 문턱(SLOP) 이상 움직여 연속 끌기(스크롤)에 들어갔다
    slop_passed: bool,
    /// 이 손가락이 마지막으로 받아들인 하드웨어 시각(us). 50ms 이내의 늦은 과거 패킷을 걸러낸다
    last_hw_us: Option<u64>,
    /// 이 손가락이 현재 기준으로 삼는 화면 좌표계 스냅샷 (회전·배치·미러 전환 시 손가락별로 독립 재기준화)
    mapping: Option<TouchMapping>,
    /// 손가락으로 꺼내 둔 막대를 눌렀다. 떼면 그 막대를 놓는다
    held_bar: Option<Bar>,
}

/// 터치 상태 (BuntState::touch)
#[derive(Default)]
pub struct Touch {
    /// 붙어 있는 터치 장치 (입력 장치 ID). 하나라도 있으면 seat이 터치를 연다
    devices: Vec<String>,
    fingers: Vec<Finger>,
    swipe: Option<EdgeSwipe>,
    side_pull: Option<SideEdgePull>,
    /// 손가락으로 꺼내 둔 막대 (Bar::index 순서)
    held: [bool; 2],
    /// 손가락을 쓴 뒤로 포인터를 움직이지 않았다. 그동안 포인터 자리로는 막대를 꺼내거나 붙들지 않는다
    pointer_idle: bool,
    /// 열린 팝업 메뉴의 그랩 (state.rs의 XdgShellHandler::grab). 손가락으로 그 밖을 누르면 닫는다
    pub(crate) popup_grab: Option<PopupGrab<BuntState>>,
    /// 터치와 마우스 동기화: 손가락을 다 뗀 뒤 포인터를 둘 자리. 첫 손가락이 닿을 때 그 자리로 정하고 포인터를 그 아래
    /// 표면에 들여보낸다(pointer_follows_touch). 마지막 손가락을 뗀 자리로 고치고, POINTER_LEAVE_DELAY 뒤에 포인터를
    /// 그 자리로 옮겨 앱에서 빼낸다(pointer_leaves_after_touch). 그사이 사람이 포인터 장치를 쓰면(stop_following) 버린다
    follow: Option<Point<f64, Logical>>,
    /// 첫 손가락이 끌기(스크롤)가 되어 포인터를 앱에서 이미 빼냈다 (pointer_leaves_on_drag)
    dragged_out: bool,
    /// 빼내기를 잰 차례. 손가락이 다시 닿으면 늘어 앞서 잰 빼내기를 버린다
    leave_turn: u64,
    /// 단일 손가락 연속 스크롤의 VBlank 정렬 리샘플러와 페이지 플립 휴지 시의 보조 타이머
    resampler: Option<TouchResampler>,
    resampler_timer: Option<u64>,
    resampler_generation: u64,
    /// 현재 진행 중인 터치 시퀀스에서 클라이언트에 보낸 마지막 wl_touch 시각(ms).
    /// 시계 점프·리샘플 플러시·손가락 떼기·둘째 손가락 터치가 겹쳐도 시각이 뒤로 가지 않게 지킨다
    last_client_time_ms: Option<u32>,
    /// 마지막으로 관측한 터치 출력 매핑 (회전 시 grip_side 초기화 판정용)
    last_mapping: Option<TouchMapping>,
}

impl Touch {
    /// 현재 터치 시퀀스의 클라이언트 시각이 이전 전송 시각보다 뒤로 가지 않게 맞춘다
    fn next_client_time_ms(&mut self, candidate_ms: u32) -> u32 {
        let time = match self.last_client_time_ms {
            Some(prev) => monotonic_time_ms(prev, candidate_ms),
            None => candidate_ms,
        };
        self.last_client_time_ms = Some(time);
        time
    }
    /// 손가락으로 꺼낸 막대를 붙들고 있는지 (state.rs의 update_bars). 앞의 창이 막대를 덮지 않게 되면(`covered`가
    /// 거짓) 놓는다: 막대는 그대로 보이고, 다시 덮일 때 붙든 채 남지 않는다
    pub fn keeps_bar(&mut self, bar: Bar, covered: bool) -> bool {
        let held = &mut self.held[bar.index()];
        if !covered {
            *held = false;
        }
        *held
    }

    /// 손가락을 쓴 뒤로 포인터를 움직이지 않았는지 (update_bars)
    pub fn pointer_idle(&self) -> bool {
        self.pointer_idle
    }

    /// 화면에 사람의 손가락이 닿아 있는지. 에이전트는 손가락을 쓰지 않는다 (agent_guard.rs의 사람 우선 규칙)
    pub fn fingers_down(&self) -> bool {
        !self.fingers.is_empty()
    }

    /// 단일 손가락 터치 리샘플러가 현재 활성화되어 있는지 (VBlank 핫패스 빠른 분기용)
    pub fn has_resampler(&self) -> bool {
        self.resampler.is_some()
    }

    /// 먼저 닿은 손가락의 슬롯
    pub fn first_slot(&self) -> Option<TouchSlot> {
        self.fingers.first().map(|finger| finger.slot)
    }

    /// 누른 serial에 해당하는 손가락 슬롯 (터치 DnD 시작 손가락 식별용)
    pub fn slot_for_serial(&self, serial: Serial) -> Option<TouchSlot> {
        self.fingers
            .iter()
            .find(|finger| finger.serial == serial)
            .map(|finger| finger.slot)
    }

    /// 특정 슬롯 손가락의 지금 자리 (전역 논리 좌표). 손가락으로 시작한 끌기의 아이콘을 여기에 그린다 (dnd.rs)
    pub fn finger_position(&self, slot: TouchSlot) -> Option<Point<f64, Logical>> {
        self.fingers
            .iter()
            .find(|finger| finger.slot == slot)
            .map(|finger| finger.position)
    }

    /// 사람이 포인터를 움직였다 (input.rs의 pointer_moved). 손가락으로 꺼낸 막대는 포인터의 규칙(막대를 떠나면 잠시 뒤
    /// 숨기)으로 돌아간다
    pub fn pointer_moved(&mut self) {
        self.pointer_idle = false;
        self.held = [false; 2];
        self.stop_following();
    }

    /// 포인터를 손가락에 맞춰 둔 것을 그만둔다: 포인터 장치를 썼으니 손가락을 뗀 뒤 포인터를 앱에서 빼내지 않는다
    pub fn stop_following(&mut self) {
        self.follow = None;
    }

    /// 손가락이 막대 `on`(막대가 아니면 None)을 눌렀다. 손가락으로 꺼내 둔 다른 막대는 놓고, 누른 막대가 꺼내 둔 막대면
    /// 그 막대를 돌려준다(그 손가락을 떼면 놓는다). 놓은 막대가 있으면 둘째 값이 참이다
    fn touched(&mut self, on: Option<Bar>) -> (Option<Bar>, bool) {
        let mut kept = None;
        let mut released = false;
        for bar in Bar::ALL {
            let held = &mut self.held[bar.index()];
            if !*held {
                continue;
            }
            if on == Some(bar) {
                kept = Some(bar);
            } else {
                *held = false;
                released = true;
            }
        }
        (kept, released)
    }

    fn position(&self, slot: TouchSlot) -> Option<usize> {
        self.fingers.iter().position(|finger| finger.slot == slot)
    }
}

/// 기본 터치 그랩 (state.rs가 seat에 둔다)
pub fn default_grab<D: SeatHandler + 'static>() -> Box<dyn TouchGrab<D>> {
    Box::new(PerSlotGrab::<D> {
        start_data: GrabStartData {
            focus: None,
            slot: TouchSlot::default(),
            location: Point::default(),
        },
    })
}

/// 기본 터치 그랩: 손가락마다 누른 자리 아래의 표면에 보낸다. smithay의 DefaultGrab은 첫 손가락의 표면에 뒤의 손가락도
/// 보내지만(TouchDownGrab), 태블릿에서는 두 앱을 함께 누르고 끈다. 첫 손가락이 닿으면 암묵 그랩(ImplicitGrab)을 연다
pub struct PerSlotGrab<D: SeatHandler> {
    /// 트레잇이 요구한다. smithay는 기본 그랩에 묻지 않는다
    start_data: GrabStartData<D>,
}

impl<D: SeatHandler + 'static> TouchGrab<D> for PerSlotGrab<D> {
    fn down(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        focus: Option<(D::TouchFocus, Point<f64, Logical>)>,
        event: &DownEvent,
        seq: Serial,
    ) {
        handle.down(data, focus.clone(), event, seq);
        let grab = ImplicitGrab {
            start_data: GrabStartData {
                focus,
                slot: event.slot,
                location: event.location,
            },
            slots: vec![event.slot],
        };
        handle.set_grab(self, data, event.serial, grab);
    }

    fn up(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &UpEvent,
        seq: Serial,
    ) {
        handle.up(data, event, seq);
    }

    fn motion(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        focus: Option<(D::TouchFocus, Point<f64, Logical>)>,
        event: &MotionEvent,
        seq: Serial,
    ) {
        handle.motion(data, focus, event, seq);
    }

    fn frame(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>, seq: Serial) {
        handle.frame(data, seq);
    }

    fn cancel(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>, seq: Serial) {
        handle.cancel(data, seq);
    }

    fn shape(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &ShapeEvent,
        seq: Serial,
    ) {
        handle.shape(data, event, seq);
    }

    fn orientation(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &OrientationEvent,
        seq: Serial,
    ) {
        handle.orientation(data, event, seq);
    }

    fn start_data(&self) -> &GrabStartData<D> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut D) {}
}

/// 손가락이 닿아 있는 동안의 암묵 그랩. 손가락마다 제 표면에 보낸다(smithay의 TouchDownGrab은 첫 손가락의 표면에
/// 보낸다). 이 그랩의 serial(첫 손가락의 누르기)과 시작 정보로 smithay가 앱의 끌어 놓기(wl_data_device.start_drag)를
/// 받는다. 이 그랩이 열린 뒤 닿은 손가락을 모두 떼면 끝난다
pub struct ImplicitGrab<D: SeatHandler> {
    start_data: GrabStartData<D>,
    /// 이 그랩이 열린 뒤 닿아 아직 떼지 않은 손가락
    slots: Vec<TouchSlot>,
}

impl<D: SeatHandler + 'static> TouchGrab<D> for ImplicitGrab<D> {
    fn down(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        focus: Option<(D::TouchFocus, Point<f64, Logical>)>,
        event: &DownEvent,
        seq: Serial,
    ) {
        handle.down(data, focus, event, seq);
        if !self.slots.contains(&event.slot) {
            self.slots.push(event.slot);
        }
    }

    fn up(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &UpEvent,
        seq: Serial,
    ) {
        handle.up(data, event, seq);
        self.slots.retain(|slot| *slot != event.slot);
        if self.slots.is_empty() {
            handle.unset_grab(self, data);
        }
    }

    fn motion(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        focus: Option<(D::TouchFocus, Point<f64, Logical>)>,
        event: &MotionEvent,
        seq: Serial,
    ) {
        handle.motion(data, focus, event, seq);
    }

    fn frame(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>, seq: Serial) {
        handle.frame(data, seq);
    }

    fn cancel(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>, seq: Serial) {
        handle.cancel(data, seq);
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &ShapeEvent,
        seq: Serial,
    ) {
        handle.shape(data, event, seq);
    }

    fn orientation(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &OrientationEvent,
        seq: Serial,
    ) {
        handle.orientation(data, event, seq);
    }

    fn start_data(&self) -> &GrabStartData<D> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut D) {}
}

/// 고른 손가락의 앱에 wl_touch.cancel을 보내는 한 번 쓰는 그랩. smithay 0.7의 TouchHandle::cancel은 모든 손가락의
/// 앱을 멈추고, 그나마 frame을 보낸 뒤에는 아무것도 보내지 않는다(frame과 같은 seq 비교를 거친다). 다른 앱의 손가락은
/// 그대로 두고 한 앱만 멈추려고, 이 그랩을 끼운 뒤 TouchHandle::cancel로 smithay가 매기는 seq를 받아 그 앱에만 보낸다.
/// 터치 seq는 TouchHandle 안에서 세므로, 밖의 serial로 보내면 그 앱의 다음 터치 이벤트가 걸러진다
struct CancelGrab<D: SeatHandler> {
    seat: Seat<D>,
    /// 거둘 손가락: 손가락, 마지막 자리, 받던 표면
    fingers: Vec<(TouchSlot, Point<f64, Logical>, WlSurface)>,
    /// 다른 앱의 남은 손가락이 있을 때 되살릴 암묵 그랩
    restore_implicit: Option<(Serial, GrabStartData<D>, Vec<TouchSlot>)>,
    start_data: GrabStartData<D>,
}

impl<D: SeatHandler> CancelGrab<D> {
    fn new(
        seat: Seat<D>,
        fingers: Vec<(TouchSlot, Point<f64, Logical>, WlSurface)>,
        restore_implicit: Option<(Serial, GrabStartData<D>, Vec<TouchSlot>)>,
    ) -> Self {
        let (slot, location) = fingers
            .first()
            .map(|(slot, location, _)| (*slot, *location))
            .unwrap_or_default();
        Self {
            seat,
            fingers,
            restore_implicit,
            // 표면이 없으므로 smithay가 사라진 표면의 그랩으로 보고 버리지 않는다
            start_data: GrabStartData {
                focus: None,
                slot,
                location,
            },
        }
    }
}

impl<D> TouchGrab<D> for CancelGrab<D>
where
    D: SeatHandler<TouchFocus = WlSurface> + 'static,
{
    fn cancel(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>, seq: Serial) {
        // 앱의 wl_touch마다 한 번씩 간다. 같은 앱의 둘째 손가락은 smithay가 같은 seq로 거른다
        for (_, _, surface) in &self.fingers {
            <WlSurface as TouchTarget<D>>::cancel(surface, &self.seat, data, seq);
        }
        // smithay가 기억하는 그 손가락의 표면을 비운다. 표면 없는 누르기는 아무에게도 가지 않고, 그 손가락의 다음
        // 움직임과 떼기도 아무에게도 가지 않게 된다
        for (slot, location, _) in &self.fingers {
            let event = DownEvent {
                slot: *slot,
                location: *location,
                serial: SERIAL_COUNTER.next_serial(),
                time: 0,
            };
            handle.down(data, None, &event, seq);
        }
        if let Some((serial, start_data, slots)) = self.restore_implicit.take()
            && !slots.is_empty()
        {
            handle.set_grab(self, data, serial, ImplicitGrab { start_data, slots });
        } else {
            handle.unset_grab(self, data);
        }
    }

    // 끼운 바로 뒤에 cancel을 부르므로 다른 이벤트는 오지 않는다. 와도 그대로 보낸다

    fn down(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &DownEvent,
        seq: Serial,
    ) {
        handle.down(data, focus, event, seq);
    }

    fn up(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &UpEvent,
        seq: Serial,
    ) {
        handle.up(data, event, seq);
    }

    fn motion(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
        seq: Serial,
    ) {
        handle.motion(data, focus, event, seq);
    }

    fn frame(&mut self, data: &mut D, handle: &mut TouchInnerHandle<'_, D>, seq: Serial) {
        handle.frame(data, seq);
    }

    fn shape(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &ShapeEvent,
        seq: Serial,
    ) {
        handle.shape(data, event, seq);
    }

    fn orientation(
        &mut self,
        data: &mut D,
        handle: &mut TouchInnerHandle<'_, D>,
        event: &OrientationEvent,
        seq: Serial,
    ) {
        handle.orientation(data, event, seq);
    }

    fn start_data(&self) -> &GrabStartData<D> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut D) {}
}

/// 손가락으로 창을 옮기거나 크기를 바꾸는 중이다 (grabs.rs)
fn is_window_grab(touch: &TouchHandle<BuntState>) -> bool {
    touch
        .with_grab(|_, grab| {
            grab.is::<TouchMoveSurfaceGrab>() || grab.is::<TouchResizeSurfaceGrab>()
        })
        .unwrap_or(false)
}

/// 앱이 연 터치 그랩(끌어 놓기)이 손가락을 받는 중이면 그 그랩의 시작 serial을 돌려준다
pub(crate) fn touch_dnd_grab_serial(touch: &TouchHandle<BuntState>) -> Option<Serial> {
    touch
        .with_grab(|serial, grab| {
            (!(grab.is::<ImplicitGrab<BuntState>>()
                || grab.is::<TouchMoveSurfaceGrab>()
                || grab.is::<TouchResizeSurfaceGrab>()))
            .then_some(serial)
        })
        .flatten()
}

/// 앱이 연 터치 그랩(끌어 놓기)이 손가락을 받는 중이다. 그 그랩은 손가락 아래의 표면을 놓을 곳으로 쓴다
fn is_foreign_grab(touch: &TouchHandle<BuntState>) -> bool {
    touch_dnd_grab_serial(touch).is_some()
}

impl BuntState {
    pub(crate) fn on_touch_down<I: InputBackend>(&mut self, event: I::TouchDownEvent) {
        if let Some(pos) = self.touch_location::<I, _>(&event) {
            self.touch_down(event.slot(), pos, event.time(), event.time_msec());
        }
    }

    pub(crate) fn on_touch_motion<I: InputBackend>(&mut self, event: I::TouchMotionEvent) {
        if let Some(pos) = self.touch_location::<I, _>(&event) {
            self.touch_motion(event.slot(), pos, event.time(), event.time_msec());
        }
    }

    pub(crate) fn on_touch_up<I: InputBackend>(&mut self, event: I::TouchUpEvent) {
        self.touch_up(event.slot(), event.time_msec());
    }

    pub(crate) fn on_touch_cancel<I: InputBackend>(&mut self, event: I::TouchCancelEvent) {
        self.touch_cancelled(event.slot(), event.time_msec());
    }

    /// 장치가 한 번에 잰 손가락들의 끝. 그사이 이벤트를 받은 앱에 wl_touch.frame을 보낸다
    pub(crate) fn on_touch_frame<I: InputBackend>(&mut self, event: I::TouchFrameEvent) {
        if let Some(touch) = self.seat.get_touch() {
            touch.frame(self);
        }
        // 마지막 손가락을 뗀 프레임 뒤 조금 있다가 포인터를 앱에서 빼낸다. 앱은 wl_touch.frame에서 떼기를 처리하고
        // 그 뒤에 호환 마우스 이벤트로 hover를 남기므로(Firefox는 떼기 뒤 50ms쯤에 남겼다, TB375FC) 바로 빼내면 hover가
        // 다시 남는다
        if self.touch.fingers.is_empty() && self.touch.follow.is_some() {
            self.touch.leave_turn += 1;
            let turn = self.touch.leave_turn;
            let time = event.time_msec();
            let source = self.loop_handle.insert_source(
                Timer::from_duration(POINTER_LEAVE_DELAY),
                move |_, _, state| {
                    if state.touch.leave_turn == turn && state.touch.fingers.is_empty() {
                        let delay = u32::try_from(POINTER_LEAVE_DELAY.as_millis()).unwrap_or(0);
                        state.pointer_leaves_after_touch(time.wrapping_add(delay));
                    }
                    TimeoutAction::Drop
                },
            );
            if let Err(err) = source {
                tracing::warn!("failed to time the pointer leaving after a touch: {err}");
            }
        }
    }

    /// 터치와 마우스 동기화 (첫 손가락이 닿았다). 포인터를 손가락 자리 `pos`로 옮기고 그 아래 표면 `focus`에 들여보낸다.
    /// 그래야 손가락을 쓴 뒤 마우스를 움직이지 않고 누르거나 굴려도 마지막으로 만진 자리에 간다(Windows, ChromeOS와 같다).
    /// 전에는 포인터가 옛 자리에 남아, 터치로 다른 곳을 만진 뒤 마우스 단추를 누르면 옛 자리(예: 영상의 재생 단추)가
    /// 눌렸고, 옛 자리의 hover도 그대로 남았다. 커서는 그리지 않는다(input_mode.rs의 cursor_shown, 손가락을 쓰면 숨는다).
    ///
    /// 사람의 손가락만 이 길로 온다. 에이전트의 포인터(agent.rs의 pointer_moved)와 사람 우선 규칙(agent_guard.rs)은
    /// 건드리지 않는다. 포인터가 잡혀 있으면(메뉴, 끌기) 지금은 잡기에 맡기고 옮기지 않는다. 손가락을 뗀 뒤에 다시 본다
    fn pointer_follows_touch(
        &mut self,
        pos: Point<f64, Logical>,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        time: u32,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pointer.is_grabbed() {
            return;
        }
        pointer.motion(
            self,
            focus,
            &PointerMotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    /// 터치와 마우스 동기화 (마지막 손가락을 뗐다). 포인터는 손가락을 뗀 자리에 두고 앱에서만 빼낸다(wl_pointer.leave).
    /// 앱은 손가락으로 누른 단추에 호환 마우스 이벤트로 hover를 남기는데(Firefox는 마우스를 움직일 때까지 둔다), 포인터가
    /// 떠나면 지운다. 그래서 손가락을 뗀 뒤 단추가 눌린 채(밝은 채) 남지 않는다. 마우스를 움직이거나 누르면 그 자리에서
    /// 다시 들어간다(input.rs의 pointer_reenters)
    ///
    /// 손가락으로 연 메뉴(GTK 팝오버, 예: 메뉴 막대 시계의 알림 센터)는 포인터를 잡는다(state.rs의 grab). 같은 앱의 다른
    /// 표면(바탕화면)을 누르면 앱이 스스로 메뉴를 닫는데(touch.rs의 close_menus_outside는 같은 앱이라 두었다), smithay는
    /// 끝난 메뉴의 포인터 잡기를 다음 포인터 이벤트에야 풀고 그 움직임을 버린다. 그래서 전에는 포인터가 메뉴를 연 시계에
    /// 남아 시계의 hover가 지워지지 않았고, 마우스를 움직이면 커서가 시계에서 나타났다(TB375FC, 사람이 영상으로 알림).
    /// 끝난 메뉴의 잡기는 여기서 먼저 푼다. 다른 잡기(끌기, 창 옮기기, 아직 열린 메뉴)는 그대로 둔다
    fn pointer_leaves_after_touch(&mut self, time: u32) {
        let Some(pos) = self.touch.follow.take() else {
            return;
        };
        if self.input_devices.cursor_shown() {
            return;
        }
        self.clear_ended_popup_pointer_grab(time);
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pointer.is_grabbed() {
            return;
        }
        pointer.motion(
            self,
            None,
            &PointerMotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    /// 첫 손가락이 끌기(스크롤)가 되면 포인터를 바로 앱에서 빼낸다. 포인터는 손가락이 닿은 자리에 머무는데, 스크롤로
    /// 내용이 그 밑을 지나가면 앱(GTK 목록, 웹 페이지)이 포인터 아래로 오는 항목마다 hover를 옮겼다(TB375FC).
    /// 누르기(탭)는 그대로 두어 앱이 호환 마우스 이벤트로 누른 자리를 안다
    fn pointer_leaves_on_drag(&mut self, index: usize, pos: Point<f64, Logical>, time: u32) {
        if self.touch.dragged_out || self.touch.follow.is_none() || index != 0 {
            return;
        }
        let start = self.touch.fingers[index].start;
        if (pos.x - start.x).hypot(pos.y - start.y) < SLOP {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pointer.is_grabbed() {
            return;
        }
        self.touch.dragged_out = true;
        pointer.motion(
            self,
            None,
            &PointerMotionEvent {
                location: start,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    /// 터치 장치의 자리를 터치 화면의 전역 논리 좌표로 바꾼다 (스타일러스도 함께 쓴다)
    pub(crate) fn touch_location<I: InputBackend, E: AbsolutePositionEvent<I>>(
        &self,
        event: &E,
    ) -> Option<Point<f64, Logical>> {
        // 기기에 붙은 화면이 미러 복제본이면(mirror.rs) 그 화면은 Space 밖에 있다. 손가락이 닿은 곳을 복제본에
        // 보이는 원본 장면의 자리로 옮긴다. 전에는 첫 화면(원본)으로 가서, 비율이 다르면 닿은 곳과 다른 곳을 눌렀다
        let pos = if let Some((replica, source)) = self.builtin_replica() {
            self.mirrored_touch_location::<I, E>(event, &replica, &source)?
        } else {
            let output = self.touch_output()?;
            let geo = self.space.output_geometry(&output)?;
            let transform = output.current_transform();
            let device = event.position_transformed(native_size(transform, geo.size));
            if !device.x.is_finite() || !device.y.is_finite() {
                return None;
            }
            to_global(device, transform, geo)
        };
        (pos.x.is_finite() && pos.y.is_finite()).then_some(pos)
    }

    /// 미러 복제본(`replica`)에 닿은 자리를 원본 화면(`source`)의 전역 논리 좌표로 바꾼다. 복제본은 원본을 비율을
    /// 지켜 가운데에 보이므로(mirror::fit) 그 셈을 거꾸로 푼다. 검은 띠에 닿으면 원본의 가장자리로 둔다
    fn mirrored_touch_location<I: InputBackend, E: AbsolutePositionEvent<I>>(
        &self,
        event: &E,
        replica: &Output,
        source: &Output,
    ) -> Option<Point<f64, Logical>> {
        let replica_size = visible_pixels(replica)?;
        let source_size = visible_pixels(source)?;
        let source_geo = self.space.output_geometry(source)?;
        // 패널 본디 방향의 장치 좌표를 복제본에 보이는 방향의 픽셀로 (to_global과 같은 셈, 배율 1)
        let transform = replica.current_transform();
        let screen: Size<i32, Logical> = (replica_size.w, replica_size.h).into();
        let device = event.position_transformed(native_size(transform, screen));
        if !device.x.is_finite() || !device.y.is_finite() {
            return None;
        }
        let local = to_global(device, transform, Rectangle::from_size(screen));
        let at: Point<f64, Physical> = (
            local.x / f64::from(screen.w.max(1)),
            local.y / f64::from(screen.h.max(1)),
        )
            .into();
        let on_source = crate::mirror::to_source(at, source_size, replica_size);
        let last = |size: i32| f64::from(size - 1).max(0.0);
        let x = (on_source.x * f64::from(source_geo.size.w)).clamp(0.0, last(source_geo.size.w));
        let y = (on_source.y * f64::from(source_geo.size.h)).clamp(0.0, last(source_geo.size.h));
        Some(Point::from((x, y)) + source_geo.loc.to_f64())
    }

    /// 터치 화면이 붙은 화면: 기기에 붙은 화면이 먼저고, 없으면(QEMU) 첫 화면이다(smithay anvil과 같다). 장치마다 화면을
    /// 고르는 것(udev의 WL_OUTPUT)은 터치 화면을 둘 넘게 붙이는 기기에서 더한다
    fn touch_output(&self) -> Option<Output> {
        self.space
            .outputs()
            .find(|output| is_builtin(&output.name()))
            .or_else(|| self.space.outputs().next())
            .cloned()
    }

    /// 터치 입력을 받는 앱이 프레임 콜백을 받는 출력 (내장 패널이 미러 복제본이면 원본 화면)
    pub(crate) fn touch_frame_output(&self) -> Option<Output> {
        if let Some((_, source)) = self.builtin_replica() {
            Some(source)
        } else {
            self.touch_output()
        }
    }

    /// 현재 터치 좌표를 전역 논리 좌표로 바꾸는 화면 배치 스냅샷
    fn touch_mapping(&self) -> Option<TouchMapping> {
        if let Some((replica, source)) = self.builtin_replica() {
            let replica_size = visible_pixels(&replica)?;
            let source_size = visible_pixels(&source)?;
            let source_geo = self.space.output_geometry(&source)?;
            return Some(TouchMapping {
                transform: replica.current_transform(),
                output: replica,
                geo: source_geo,
                mirror_source: Some((source, source_size, replica_size)),
            });
        }
        let output = self.touch_output()?;
        let geo = self.space.output_geometry(&output)?;
        Some(TouchMapping {
            transform: output.current_transform(),
            output,
            geo,
            mirror_source: None,
        })
    }

    fn disarm_touch_resampler_timer(&mut self) {
        // The timer may already be in calloop's ready batch when a VBlank
        // consumes the sample. Let that callback expire without touching a newer timer.
        self.touch.resampler_timer = None;
    }

    pub(crate) fn clear_touch_resampler(&mut self) {
        self.touch.resampler = None;
        self.disarm_touch_resampler_timer();
    }

    /// 화면 회전·크기·배치·출력 분리·미러 전환 시 실제 터치 좌표계가 달라졌을 때만 리샘플 버퍼와
    /// 진행 중이던 가장자리 스와이프·손가락 기준 매핑을 무효화한다 (무관한 외부 모니터 변경 시 진행 중인 터치 유지)
    pub(crate) fn invalidate_touch_mapping(&mut self) {
        let current = self.touch_mapping();
        if self.touch.last_mapping != current {
            self.touch.last_mapping = current.clone();
            self.note_grip_hint(crate::osk::GripSide::Unknown);
        }
        if self
            .touch
            .resampler
            .as_ref()
            .is_some_and(|resampler| !resampler.mapping_matches(current.as_ref()))
        {
            self.clear_touch_resampler();
        }
        let mut swipe_invalid = false;
        for finger in &mut self.touch.fingers {
            if finger.mapping != current {
                finger.mapping = None;
                if self
                    .touch
                    .swipe
                    .as_ref()
                    .is_some_and(|swipe| swipe.slot == finger.slot)
                {
                    swipe_invalid = true;
                }
            }
        }
        if swipe_invalid {
            self.touch.swipe = None;
        }
        if self.touch.side_pull.is_some_and(|pull| {
            self.touch
                .fingers
                .iter()
                .any(|f| f.slot == pull.slot && f.mapping.is_none())
        }) {
            self.touch.side_pull = None;
        }
    }

    /// 버퍼에 남아 있던 최신 원시 터치 좌표를 즉시 내보내고 리샘플러를 비운다 (손가락 떼기, 둘째 손가락 터치, 창·끌기 그랩 전환 전)
    pub(crate) fn flush_touch_resampler(&mut self, max_time_ms: Option<u32>) {
        self.disarm_touch_resampler_timer();
        let Some(mut resampler) = self.touch.resampler.take() else {
            return;
        };
        let current_mapping = self.touch_mapping();
        if !resampler.mapping_matches(current_mapping.as_ref()) {
            return;
        }
        let Some((slot, pos, time)) = resampler.take_final_unemitted(max_time_ms) else {
            return;
        };
        let valid_target = self.touch.fingers.iter().any(|finger| {
            finger.slot == slot
                && finger.route == Route::Client
                && finger.forwarded
                && finger
                    .focus
                    .as_ref()
                    .is_some_and(|(surface, _)| surface.alive())
        });
        if !valid_target {
            return;
        }
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        let focus = if is_foreign_grab(&touch) {
            self.surface_under(pos)
        } else {
            None
        };
        let client_time = self.touch.next_client_time_ms(time);
        touch.motion(
            self,
            focus,
            &MotionEvent {
                slot,
                location: pos,
                time: client_time,
            },
        );
        touch.frame(self);
    }

    fn touch_resampler_eligible(&self, slot: TouchSlot) -> bool {
        if self.touch.fingers.len() != 1
            || self.touch.swipe.is_some()
            || self.touch.side_pull.is_some()
        {
            return false;
        }
        let finger = &self.touch.fingers[0];
        if finger.slot != slot
            || finger.route != Route::Client
            || !finger.forwarded
            || !finger.slop_passed
            || !finger
                .focus
                .as_ref()
                .is_some_and(|(surface, _)| surface.alive())
        {
            return false;
        }
        if self.dnd_icon.as_ref().is_some_and(|icon| icon.by_touch()) {
            return false;
        }
        self.seat
            .get_touch()
            .is_some_and(|touch| !is_window_grab(&touch) && !is_foreign_grab(&touch))
    }

    /// 디스플레이 VBlank(또는 페이지 플립 휴지 시의 보조 타이머) 주기에 맞춰 보간된 wl_touch.motion + frame을 내보낸다
    pub(crate) fn tick_touch_resampler(&mut self, now: Instant, interval: Duration) {
        let Some(slot) = self.touch.resampler.as_ref().map(|r| r.slot) else {
            self.disarm_touch_resampler_timer();
            return;
        };
        let current_mapping = self.touch_mapping();
        if self
            .touch
            .resampler
            .as_ref()
            .is_some_and(|resampler| !resampler.mapping_matches(current_mapping.as_ref()))
        {
            self.clear_touch_resampler();
            return;
        }
        if !self.touch_resampler_eligible(slot) {
            self.flush_touch_resampler(None);
            return;
        }
        let emitted = self
            .touch
            .resampler
            .as_mut()
            .and_then(|resampler| resampler.sample_at_tick(now, interval));
        if let Some((slot, pos, time)) = emitted
            && let Some(touch) = self.seat.get_touch()
        {
            let client_time = self.touch.next_client_time_ms(time);
            touch.motion(
                self,
                None,
                &MotionEvent {
                    slot,
                    location: pos,
                    time: client_time,
                },
            );
            touch.frame(self);
        }
        if !self
            .touch
            .resampler
            .as_ref()
            .is_some_and(TouchResampler::has_pending)
        {
            self.disarm_touch_resampler_timer();
        }
    }

    fn arm_touch_resampler_timer(&mut self, interval: Duration, vblank_active: bool) {
        if self.touch.resampler_timer.is_some() {
            return;
        }
        let initial = if vblank_active {
            interval + interval / 4
        } else {
            interval
        };
        self.touch.resampler_generation = self.touch.resampler_generation.wrapping_add(1);
        let generation = self.touch.resampler_generation;
        let result = self
            .loop_handle
            .insert_source(Timer::from_duration(initial), move |_, _, state| {
                if state.touch.resampler_timer != Some(generation) {
                    return TimeoutAction::Drop;
                }
                let Some((interval, vblank_active)) = state.touch_vblank_cadence() else {
                    state.touch.resampler_timer = None;
                    state.flush_touch_resampler(None);
                    return TimeoutAction::Drop;
                };
                let now = Instant::now();
                let since_tick = state
                    .touch
                    .resampler
                    .as_ref()
                    .and_then(|r| r.last_tick_at)
                    .map(|last| now.saturating_duration_since(last));
                if let Some(since) = since_tick
                    && since < interval
                {
                    if !state
                        .touch
                        .resampler
                        .as_ref()
                        .is_some_and(TouchResampler::has_pending)
                    {
                        state.touch.resampler_timer = None;
                        return TimeoutAction::Drop;
                    }
                    let period = if vblank_active {
                        interval + interval / 4
                    } else {
                        interval
                    };
                    return TimeoutAction::ToDuration(
                        period.saturating_sub(since).max(Duration::from_millis(1)),
                    );
                }
                state.tick_touch_resampler(now, interval);
                if state
                    .touch
                    .resampler
                    .as_ref()
                    .is_some_and(TouchResampler::has_pending)
                {
                    let next = if vblank_active {
                        interval + interval / 4
                    } else {
                        interval
                    };
                    TimeoutAction::ToDuration(next)
                } else {
                    state.touch.resampler_timer = None;
                    TimeoutAction::Drop
                }
            });
        match result {
            Ok(_) => self.touch.resampler_timer = Some(generation),
            Err(err) => {
                tracing::warn!("failed to arm touch resampler timer: {err}");
                self.flush_touch_resampler(None);
            }
        }
    }

    /// 손가락 하나가 전역 좌표 `pos`에 닿았다 (`hw_us`는 장치 시각 us, `time`은 ms)
    fn touch_down(&mut self, slot: TouchSlot, pos: Point<f64, Logical>, hw_us: u64, time: u32) {
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return;
        }
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        // 같은 손가락이 떼기 없이 다시 닿았다(장치가 떼기를 빠뜨렸다). 앞의 것을 끝낸다
        if self.touch.position(slot).is_some() {
            self.touch_up(slot, time);
        }
        // 둘째 손가락이 닿으면 다중 터치 제스처이므로 앞서 보류 중이던 단일 손가락 리샘플 좌표를 먼저 비운다
        self.flush_touch_resampler(Some(time));
        self.touch.pointer_idle = true;
        // 다른 손가락이 닿으면 가장자리 스와이프가 아니다. 여러 손가락의 제스처는 앱의 것이다
        self.touch.swipe = None;
        self.queue_redraw_all();
        let focus_before = self.keyboard_focus();
        let serial = SERIAL_COUNTER.next_serial();
        let mut finger = Finger {
            slot,
            serial,
            route: Route::Client,
            start: pos,
            position: pos,
            focus: self.surface_under(pos),
            forwarded: false,
            slop_passed: false,
            last_hw_us: Some(hw_us),
            mapping: self.touch_mapping(),
            held_bar: None,
        };
        // A second finger can land outside the tiny handle, before a new
        // input region could even be committed. Cancel the handle sequence
        // at the seat, and do not pass the cancelling finger to the app below.
        let handle = self.touch.fingers.iter()
            .filter(|f| matches!(f.route, Route::Client | Route::Cancelled))
            .filter_map(|f| f.focus.as_ref().map(|(surface, _)| surface))
            .find(|surface| self.is_tablet_handle(surface))
            .cloned();
        if self.session_lock.is_locked() {
            // 잠긴 동안에는 잠금 표면만 받는다(surface_under). 누른 화면의 잠금 표면에 키보드를 준다
            self.focus_lock_surface_at(pos);
        } else if let Some(handle) = handle {
            self.touch.side_pull = None;
            self.cancel_fingers(|surface| *surface == handle);
            finger.route = Route::Ignored;
        } else if !self.touch.fingers.is_empty()
            && finger.focus.as_ref().is_some_and(|(surface, _)| self.is_tablet_handle(surface))
        {
            // The application owns the first contact. A second finger must
            // not initiate a handle gesture or cancel the app's first touch.
            finger.route = Route::Ignored;
        } else if is_window_grab(&touch) {
            // 손가락으로 창을 옮기거나 크기를 바꾸는 동안 새로 닿은 손가락은 받지 않는다
            finger.route = Route::Ignored;
        } else {
            self.close_menus_outside(finger.focus.as_ref().map(|(surface, _)| surface));
            if self.screenshot_touch_down(pos) {
                finger.route = Route::Screenshot;
            } else {
                self.finger_pressed(&mut finger, time);
            }
        }
        if finger.route != Route::Ignored && self.touch.fingers.is_empty() {
            self.frame_floor_touch_active();
        }
        if finger.route == Route::Client {
            // 터치와 마우스 동기화: 첫 손가락이 닿은 자리로 포인터를 옮긴다 (pointer_follows_touch). 앞서 잰
            // 빼내기는 버린다
            self.touch.leave_turn += 1;
            if self.touch.fingers.is_empty() {
                self.touch.follow = Some(pos);
                self.touch.dragged_out = false;
                self.pointer_follows_touch(pos, finger.focus.clone(), time);
            }
            let client_time = self.touch.next_client_time_ms(time);
            touch.down(
                self,
                finger.focus.clone(),
                &DownEvent {
                    slot,
                    location: pos,
                    serial,
                    time: client_time,
                },
            );
            finger.forwarded = true;
        }
        // 화면 키보드는 사람이 글 칸을 눌렀는지 본다(osk.rs). 여러 손가락의 제스처는 글 칸을 누른 것이 아니다
        if finger.route == Route::Client && self.touch.fingers.is_empty() {
            let surface = finger.focus.as_ref().map(|(surface, _)| surface);
            self.note_press(pos, surface, focus_before.as_ref());
        } else {
            self.note_press_cancelled();
        }
        self.touch.fingers.push(finger);
    }

    /// 앱이 받을 손가락이 닿았다. 꺼내 둔 막대를 정리하고, 포인터로 누를 때처럼 키보드 포커스를 주고, 첫 손가락이면
    /// 가장자리 스와이프를 알아보기 시작한다
    fn finger_pressed(&mut self, finger: &mut Finger, time: u32) {
        let bar = finger
            .focus
            .as_ref()
            .and_then(|(surface, _)| self.bar_of_surface(surface));
        let (held_bar, released) = self.touch.touched(bar);
        finger.held_bar = held_bar;
        if released {
            self.update_bars(None);
        }
        // 팝업 메뉴가 포인터를 잡고 있으면(같은 앱의 메뉴 안을 눌렀다) 포커스는 메뉴에 둔다 (press_button과 같다)
        if !self
            .seat
            .get_pointer()
            .is_some_and(|pointer| pointer.is_grabbed())
        {
            self.focus_at(finger.start, finger.serial);
        }
        if self.touch.fingers.is_empty() && self.screenshot_area.is_none() {
            self.touch.swipe = self.begin_edge_swipe(finger.slot, finger.start, time);
            let on_shell = finger.focus.as_ref().is_some_and(|(surface, _)| {
                self.display_handle
                    .get_client(surface.id())
                    .ok()
                    .is_some_and(|client| {
                        client
                            .get_data::<crate::state::ClientState>()
                            .is_some_and(|d| d.privileged)
                    })
            });
            if self.touch.swipe.is_none()
                && !on_shell
                && !self.session_lock.is_locked()
                && !self.cross_screen.is_active()
                && self.has_v4_watcher()
            {
                self.touch.side_pull = self.begin_side_edge_pull(finger.slot, finger.start, time);
            }
        } else {
            self.touch.side_pull = None;
        }
        let screen = self
            .space
            .outputs()
            .next()
            .and_then(|output| self.space.output_geometry(output));
        if !self.session_lock.is_locked()
            && let Some(screen) = screen
        {
            let on_shell = finger.focus.as_ref().is_some_and(|(surface, _)| {
                self.display_handle
                    .get_client(surface.id())
                    .ok()
                    .is_some_and(|client| {
                        client
                            .get_data::<crate::state::ClientState>()
                            .is_some_and(|d| d.privileged)
                    })
            });
            if !on_shell {
                let mut pts: Vec<Point<f64, Logical>> = self
                    .touch
                    .fingers
                    .iter()
                    .map(|f| f.position)
                    .collect();
                pts.push(finger.start);
                if let Some(grip) = classify_grip_side(screen, &pts) {
                    self.note_grip_hint(grip);
                }
            }
        }
    }

    /// 손가락이 전역 좌표 `pos`로 움직였다
    fn touch_motion(&mut self, slot: TouchSlot, pos: Point<f64, Logical>, hw_us: u64, time: u32) {
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return;
        }
        let Some(index) = self.touch.position(slot) else {
            return;
        };
        // 50ms 이내의 늦은 과거 패킷은 손가락 위치·스와이프·리샘플 상태를 덮어쓰지 않고 즉시 버린다
        if self.touch.fingers[index]
            .last_hw_us
            .is_some_and(|prev| {
                hw_us < prev && hw_us.saturating_add(BACKWARD_CLOCK_JITTER_MAX_US) >= prev
            })
        {
            return;
        }
        self.touch.fingers[index].last_hw_us = Some(hw_us);
        // 제스처 도중 화면 회전·배치·미러가 바뀌었으면 스와이프/리샘플러를 비우고 이 손가락의 기준점을 새 좌표계로 다시 잡는다
        let current_mapping = self.touch_mapping();
        if self.touch.fingers[index].mapping != current_mapping {
            self.clear_touch_resampler();
            self.touch.swipe = None;
            self.touch.side_pull = None;
            let finger = &mut self.touch.fingers[index];
            finger.mapping = current_mapping.clone();
            finger.start = pos;
            finger.position = pos;
            finger.slop_passed = false;
        }
        // 손가락으로 끄는 동안 아이콘이 손가락을 따라간다 (dnd.rs)
        if self.dnd_icon.as_ref().is_some_and(|icon| icon.by_touch()) {
            self.queue_redraw_all();
        }
        let finger = &mut self.touch.fingers[index];
        finger.position = pos;
        if !finger.slop_passed
            && pos.x.is_finite()
            && pos.y.is_finite()
            && (pos.x - finger.start.x).hypot(pos.y - finger.start.y) >= SLOP
        {
            finger.slop_passed = true;
        }
        match finger.route {
            Route::Client => {}
            Route::Screenshot => {
                self.screenshot_touch_motion(pos);
                return;
            }
            Route::Gesture => {
                if let Some(pull) = self
                    .touch
                    .side_pull
                    .as_mut()
                    .filter(|p| p.slot == slot && p.claimed)
                    && pull.update(pos, time) == SidePullVerdict::RecognizedLong
                {
                    let side = pull.side;
                    let y_px = pull.start_y_px();
                    self.touch.side_pull = None;
                    self.emit_edge_pull(side, crate::osk::EdgePullKind::LongRadial, y_px);
                }
                return;
            }
            Route::Cancelled | Route::Ignored => return,
        }
        let verdict = self
            .touch
            .swipe
            .as_mut()
            .filter(|swipe| swipe.slot == slot)
            .map(|swipe| (swipe.bar, swipe.update(pos, time)));
        match verdict {
            Some((bar, Swipe::Recognized)) => {
                self.touch.swipe = None;
                self.touch.side_pull = None;
                self.claim_swipe(index, bar);
                return;
            }
            Some((_, Swipe::Failed)) => self.touch.swipe = None,
            Some((_, Swipe::Undecided)) | None => {}
        }
        let side_verdict = self
            .touch
            .side_pull
            .as_mut()
            .filter(|pull| pull.slot == slot)
            .map(|pull| (pull.side, pull.start_y_px(), pull.update(pos, time)));
        match side_verdict {
            Some((_, _, SidePullVerdict::RecognizedShort)) => {
                self.claim_side_pull(index);
                return;
            }
            Some((side, y_px, SidePullVerdict::RecognizedLong)) => {
                self.touch.side_pull = None;
                self.claim_side_pull(index);
                self.emit_edge_pull(side, crate::osk::EdgePullKind::LongRadial, y_px);
                return;
            }
            Some((_, _, SidePullVerdict::Failed)) => self.touch.side_pull = None,
            Some((_, _, SidePullVerdict::Undecided)) | None => {}
        }
        self.pointer_leaves_on_drag(index, pos, time);
        if self.touch_resampler_eligible(slot)
            && pos.x.is_finite()
            && pos.y.is_finite()
            && let Some((interval, vblank_active)) = self.touch_vblank_cadence()
        {
            let now = Instant::now();
            if self
                .touch
                .resampler
                .as_ref()
                .is_some_and(|resampler| !resampler.mapping_matches(current_mapping.as_ref()))
            {
                self.clear_touch_resampler();
            }
            if let Some(resampler) = self
                .touch
                .resampler
                .as_mut()
                .filter(|resampler| resampler.slot == slot)
            {
                resampler.push_sample(pos, hw_us, now);
                if resampler.has_pending() {
                    self.arm_touch_resampler_timer(interval, vblank_active);
                }
                return;
            }
            // SLOP을 막 넘긴 첫 움직임(또는 화면 회전·배치 전환 직후 첫 움직임)은 지체 없이 바로 내보내고,
            // 그 뒤 연속 움직임부터 새 좌표계 기준으로 VBlank 주기에 맞춘다
            let Some(touch) = self.seat.get_touch() else {
                return;
            };
            let client_time = self.touch.next_client_time_ms(time);
            self.touch.resampler = Some(TouchResampler::new(
                slot,
                pos,
                hw_us,
                client_time,
                now,
                current_mapping,
            ));
            touch.motion(
                self,
                None,
                &MotionEvent {
                    slot,
                    location: pos,
                    time: client_time,
                },
            );
            return;
        } else if self.touch.resampler.is_some() {
            self.clear_touch_resampler();
        }
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        // 다른 그랩은 누른 표면에 보내므로 손가락 아래를 찾지 않는다
        let under = if is_foreign_grab(&touch) {
            self.surface_under(pos)
        } else {
            None
        };
        let client_time = self.touch.next_client_time_ms(time);
        touch.motion(
            self,
            under,
            &MotionEvent {
                slot,
                location: pos,
                time: client_time,
            },
        );
        // 손가락으로 옮기거나 크기를 바꾸는 창을 다시 그린다
        if is_window_grab(&touch) {
            self.queue_redraw_all();
        }
    }

    /// 손가락을 뗐다
    fn touch_up(&mut self, slot: TouchSlot, time: u32) {
        if self.touch.position(slot).is_none() {
            return;
        }
        if self
            .touch
            .resampler
            .as_ref()
            .is_some_and(|resampler| resampler.slot == slot)
        {
            self.flush_touch_resampler(Some(time));
        }
        let Some(index) = self.touch.position(slot) else {
            return;
        };
        let finger = self.touch.fingers.remove(index);
        if let Some(pull) = self
            .touch
            .side_pull
            .take_if(|pull| pull.slot == slot)
            && pull.claimed
        {
            self.emit_edge_pull(
                pull.side,
                crate::osk::EdgePullKind::ShortOsk,
                pull.start_y_px(),
            );
        }
        self.forget_swipe(slot);
        // 포인터는 마지막 손가락을 뗀 자리에 둔다 (pointer_leaves_after_touch)
        if self.touch.fingers.is_empty() && self.touch.follow.is_some() {
            self.touch.follow = Some(finger.position);
        }
        match finger.route {
            Route::Screenshot => self.screenshot_touch_up(finger.position),
            Route::Client => self.note_release(finger.position),
            Route::Gesture | Route::Cancelled | Route::Ignored => {}
        }
        self.end_finger(&finger, time);
    }

    /// 장치가 손가락을 거뒀다(libinput의 터치 취소: 손바닥으로 알아봤거나 장치가 멈췄다). 떼기는 오지 않는다
    fn touch_cancelled(&mut self, slot: TouchSlot, time: u32) {
        if self
            .touch
            .resampler
            .as_ref()
            .is_some_and(|resampler| resampler.slot == slot)
        {
            self.clear_touch_resampler();
        }
        let Some(index) = self.touch.position(slot) else {
            return;
        };
        let finger = &self.touch.fingers[index];
        let focus = finger.focus.as_ref().map(|(surface, _)| surface.clone());
        match (finger.route, focus) {
            // wl_touch.cancel은 그 앱의 손가락을 모두 끝낸다
            (Route::Client, Some(surface)) => {
                self.cancel_fingers(|other| other.id().same_client_as(&surface.id()))
            }
            (Route::Screenshot, _) => self.screenshot_touch_cancel(),
            _ => {}
        }
        let finger = self.touch.fingers.remove(index);
        self.forget_swipe(slot);
        self.end_finger(&finger, time);
    }

    /// 그 손가락으로 알아보던 가장자리 스와이프를 그만둔다
    fn forget_swipe(&mut self, slot: TouchSlot) {
        if self.touch.swipe.is_some_and(|swipe| swipe.slot == slot) {
            self.touch.swipe = None;
        }
        if self.touch.side_pull.is_some_and(|pull| pull.slot == slot) {
            self.touch.side_pull = None;
        }
    }

    /// 뗐거나 장치가 거둔 손가락을 마무리한다: smithay에 떼기를 보내고(앱에서 거둔 손가락은 표면이 비어 아무에게도 가지
    /// 않는다), 꺼내 둔 막대를 누른 손가락이면 그 막대를 놓는다
    fn end_finger(&mut self, finger: &Finger, time: u32) {
        if finger.forwarded
            && let Some(touch) = self.seat.get_touch()
        {
            let client_time = self.touch.next_client_time_ms(time);
            touch.up(
                self,
                &UpEvent {
                    slot: finger.slot,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: client_time,
                },
            );
        }
        if self.touch.fingers.is_empty() {
            self.touch.last_client_time_ms = None;
        }
        if let Some(bar) = finger.held_bar {
            self.touch.held[bar.index()] = false;
            self.update_bars(None);
        }
        self.queue_redraw_all();
    }

    /// 가장자리 스와이프로 잡았다: 그 손가락을 받던 앱의 터치를 거두고 막대를 꺼내 붙든다
    fn claim_swipe(&mut self, index: usize, bar: Bar) {
        let focus = self.touch.fingers[index]
            .focus
            .as_ref()
            .map(|(surface, _)| surface.clone());
        if let Some(surface) = focus {
            self.cancel_fingers(|other| other.id().same_client_as(&surface.id()));
        }
        // 거둔 손가락 가운데 이 손가락은 막대를 꺼낸 손가락이다
        self.touch.fingers[index].route = Route::Gesture;
        self.touch.held[bar.index()] = true;
        // 사람이 일부러 하는 동작이라 드물다. 포인터로 꺼낸 것과 가려 볼 수 있게 남긴다
        tracing::info!("an edge swipe reveals the hidden {bar:?}");
        self.update_bars(None);
        self.queue_redraw_all();
    }

    /// 좌우 가장자리 당기기 제스처를 확정해 앱의 터치를 wl_touch.cancel로 거둔다
    fn claim_side_pull(&mut self, index: usize) {
        let focus = self.touch.fingers[index]
            .focus
            .as_ref()
            .map(|(surface, _)| surface.clone());
        if let Some(surface) = focus {
            self.cancel_fingers(|other| other.id().same_client_as(&surface.id()));
        }
        self.touch.fingers[index].route = Route::Gesture;
    }

    /// 앱이 받던 손가락 가운데 받던 표면이 `which`에 맞는 것을 앱에서 거둔다(wl_touch.cancel). 거둔 손가락은 뗄 때까지
    /// 아무에게도 보내지 않는다
    fn cancel_fingers(&mut self, which: impl Fn(&WlSurface) -> bool) {
        self.note_press_cancelled();
        let mut cancelled = Vec::new();
        for finger in &mut self.touch.fingers {
            if finger.route != Route::Client {
                continue;
            }
            let Some((surface, _)) = &finger.focus else {
                continue;
            };
            if !which(surface) {
                continue;
            }
            if self
                .touch
                .resampler
                .as_ref()
                .is_some_and(|resampler| resampler.slot == finger.slot)
            {
                self.touch.resampler = None;
            }
            finger.route = Route::Cancelled;
            if finger.forwarded {
                cancelled.push((finger.slot, finger.position, surface.clone()));
            }
        }
        if self.touch.resampler.is_none() {
            self.disarm_touch_resampler_timer();
        }
        let Some(touch) = self.seat.get_touch() else {
            return;
        };
        if cancelled.is_empty() {
            return;
        }
        let restore_implicit = touch
            .with_grab(|serial, grab| grab.is::<ImplicitGrab<BuntState>>().then_some(serial))
            .flatten()
            .and_then(|orig_serial| {
                let remaining: Vec<&Finger> = self
                    .touch
                    .fingers
                    .iter()
                    .filter(|finger| finger.route == Route::Client && finger.forwarded)
                    .collect();
                let first = remaining.first()?;
                let slots: Vec<TouchSlot> = remaining.iter().map(|finger| finger.slot).collect();
                if let Some(old_start) = touch.grab_start_data()
                    && slots.contains(&old_start.slot)
                {
                    Some((orig_serial, old_start, slots))
                } else {
                    Some((
                        first.serial,
                        GrabStartData {
                            focus: first.focus.clone(),
                            slot: first.slot,
                            location: first.position,
                        },
                        slots,
                    ))
                }
            });
        let grab = CancelGrab::new(self.seat.clone(), cancelled, restore_implicit);
        touch.set_grab(self, grab, SERIAL_COUNTER.next_serial());
        touch.cancel(self);
    }

    /// 닿아 있는 손가락을 모두 거둔다: 화면을 잠글 때(session_lock.rs)와 터치 장치가 빠졌을 때. 손가락으로 창을 옮기거나
    /// 크기를 바꾸던 것도 그만둔다(크기 조절은 grabs.rs가 마무리한다). 거둔 손가락은 뗄 때까지 버린다
    pub(crate) fn cancel_touches(&mut self) {
        self.clear_touch_resampler();
        if let Some(touch) = self.seat.get_touch()
            && touch.is_grabbed()
        {
            touch.unset_grab(self);
        }
        if self
            .touch
            .fingers
            .iter()
            .any(|finger| finger.route == Route::Screenshot)
        {
            self.screenshot_touch_cancel();
        }
        self.cancel_fingers(|_| true);
        for finger in &mut self.touch.fingers {
            if finger.route != Route::Cancelled {
                finger.route = Route::Ignored;
            }
            finger.held_bar = None;
            finger.mapping = None;
        }
        self.touch.swipe = None;
        self.touch.side_pull = None;
        self.touch.held = [false; 2];
        self.touch.last_client_time_ms = None;
    }

    /// 터치 장치가 붙었다 (input.rs). 첫 장치면 seat에 터치를 연다. 손가락마다 누른 자리 아래의 표면에 보내는 기본
    /// 그랩을 쓴다
    pub(crate) fn touch_device_added(&mut self, id: String) {
        if !self.touch.devices.contains(&id) {
            self.touch.devices.push(id);
        }
        if self.seat.get_touch().is_none() {
            tracing::info!("a touch screen is attached; the seat offers touch");
            self.seat
                .add_touch_with_default_grab(default_grab::<BuntState>);
        }
    }

    /// 터치 장치가 빠졌다 (input.rs): 닿아 있던 손가락의 떼기가 오지 않으므로 거두고 잊는다. 남겨 두면 가장자리
    /// 스와이프(첫 손가락에서만 시작한다)가 다시 시작하지 못한다. 마지막 장치면 seat의 터치를 닫는다
    pub(crate) fn touch_device_removed(&mut self, id: &str) {
        self.cancel_touches();
        let time = self.start_time.elapsed().as_millis() as u32;
        for finger in std::mem::take(&mut self.touch.fingers) {
            self.end_finger(&finger, time);
        }
        self.touch.devices.retain(|known| known != id);
        if self.touch.devices.is_empty() && self.seat.get_touch().is_some() {
            tracing::info!("no touch screen is left; the seat stops offering touch");
            self.seat.remove_touch();
        }
    }

    /// 열린 팝업 메뉴의 그랩을 둔다 (state.rs의 XdgShellHandler::grab). 손가락으로 메뉴 밖을 누르면 닫는다
    pub(crate) fn note_popup_grab(&mut self, grab: PopupGrab<BuntState>) {
        self.touch.popup_grab = Some(grab);
    }

    /// 손가락이 열린 팝업 메뉴 밖(다른 앱의 표면이나 빈 곳)을 눌렀으면 메뉴를 모두 닫는다. 포인터로 밖을 누를 때 smithay의
    /// PopupPointerGrab이 하는 것과 같다. 같은 앱의 표면(메뉴 막대의 다른 항목 등)을 누르면 그 앱이 정하게 둔다
    /// 손가락으로 연 메뉴의 잡기를 끝내고 메뉴를 닫는다(popup_done). 잠글 때 부른다 (session_lock.rs의 close_all_menus)
    pub(crate) fn end_touch_menu_grab(&mut self) {
        if let Some(mut grab) = self.touch.popup_grab.take()
            && !grab.has_ended()
        {
            grab.ungrab(PopupUngrabStrategy::All);
        }
    }

    fn close_menus_outside(&mut self, touched: Option<&WlSurface>) {
        let Some(mut grab) = self.touch.popup_grab.take() else {
            return;
        };
        if grab.has_ended() {
            return;
        }
        let inside = touched
            .zip(grab.current_grab())
            .is_some_and(|(touched, current)| touched.id().same_client_as(&current.id()));
        if inside {
            self.touch.popup_grab = Some(grab);
            return;
        }
        grab.ungrab(PopupUngrabStrategy::All);
        // 포인터의 팝업 그랩을 풀면 키보드의 팝업 그랩도 풀리고 키보드는 메뉴를 연 표면으로 돌아간다
        // (PopupPointerGrab::unset). 그래야 이어서 누른 자리에 포커스를 줄 수 있다
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.has_grab(grab.serial())
        {
            let time = self.start_time.elapsed().as_millis() as u32;
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
        // 포인터가 다른 그랩 중이라 위에서 풀리지 않았으면 키보드도 PopupPointerGrab::unset처럼 메뉴를 연 표면에 돌려준다
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.has_grab(grab.serial())
        {
            keyboard.unset_grab(self);
            let next = grab.current_grab();
            self.commit_preedit_before_focus(next.as_ref());
            keyboard.set_focus(self, next, SERIAL_COUNTER.next_serial());
        }
    }

    /// 다 닫힌 메뉴의 잡기를 지금 푼다. 사람이 Esc로 메뉴를 닫으면 smithay의 팝업 잡기는 다음 입력 때에야 풀려, 그동안
    /// 포인터는 잡힌 것으로 보이고(사람의 잡기로 보아 에이전트의 누르기를 거절했다) 키보드는 닫힌 메뉴에 남았다(대상
    /// 확인이 FocusMoved). 다음 입력 때 smithay가 할 일(PopupPointerGrab::unset)을 먼저 해 키보드를 메뉴를 연 표면에
    /// 돌려준다. 에이전트 요청을 받을 때 부른다 (agent.rs, VM 시험)
    pub(crate) fn end_finished_menu_grab(&mut self) {
        // 이벤트 루프 끝(udev.rs)을 기다리지 않고 지워진 팝업을 지금 거둔다. 앱이 메뉴를 지운 요청과 에이전트의 다음 요청이
        // 한 차례에 오면 그때까지 잡기가 끝나지 않은 것으로 보였다
        self.popups.cleanup();
        let Some(grab) = self.touch.popup_grab.take_if(|grab| grab.has_ended()) else {
            return;
        };
        let serial = grab.serial();
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.has_grab(serial)
        {
            let time = self.start_time.elapsed().as_millis() as u32;
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.has_grab(serial)
        {
            keyboard.unset_grab(self);
            // 다 닫힌 잡기의 current_grab은 메뉴를 연 표면이다
            let next = grab.current_grab();
            self.commit_preedit_before_focus(next.as_ref());
            keyboard.set_focus(self, next, SERIAL_COUNTER.next_serial());
        }
        // 잡기는 풀렸는데 키보드 포커스가 메뉴였던 표면에 남았으면 메뉴를 연 표면으로 돌려준다. GTK4는 팝오버를 닫을 때
        // 팝업 역할만 지우고 표면은 남겨, 잡기가 먼저 풀리면 포커스가 역할 없는 표면에 머물렀다 (VM 시험)
        if self
            .keyboard_focus()
            .is_some_and(|focus| self.focus_is_stale(&focus))
        {
            self.refresh_layer_focus();
        }
    }

    /// 그 표면(이나 그 팝업)이 속한 셸 막대
    fn bar_of_surface(&self, surface: &WlSurface) -> Option<Bar> {
        let root = self.root_surface(surface);
        self.space.outputs().find_map(|output| {
            let map = layer_map_for_output(output);
            let layer = map.layer_for_surface(&root, WindowSurfaceType::TOPLEVEL)?;
            self.bar_of(layer)
        })
    }

    /// 첫 손가락이 숨은 막대의 가장자리 띠를 눌렀으면 가장자리 스와이프를 알아보기 시작한다. 막대는 첫 화면에 있다
    /// (update_bars). 화면 키보드가 보이면 아래 끝은 키보드의 맨 아랫줄이라 Dock을 꺼내지 않는다(스페이스를 치던
    /// 손가락을 거두게 되고, 꺼낸 Dock은 overlay인 키보드 밑에 가린다)
    fn begin_edge_swipe(
        &self,
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        time: u32,
    ) -> Option<EdgeSwipe> {
        let output = self.space.outputs().next()?;
        let screen = self.space.output_geometry(output)?;
        let keyboard = self.keyboard_active_or_cooling(output);
        EdgeSwipe::begin(slot, pos, time, screen, |bar| {
            self.bar_hidden(bar) && !(keyboard && bar == Bar::Dock)
        })
    }

    fn begin_side_edge_pull(
        &self,
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        time: u32,
    ) -> Option<SideEdgePull> {
        let output = self.space.outputs().next()?;
        let screen = self.space.output_geometry(output)?;
        let phys = output.physical_properties().size;
        let physical_width_mm = match output.current_transform() {
            smithay::utils::Transform::_90
            | smithay::utils::Transform::_270
            | smithay::utils::Transform::Flipped90
            | smithay::utils::Transform::Flipped270 => phys.h,
            _ => phys.w,
        };
        SideEdgePull::begin_with_physical_width(slot, pos, time, screen, physical_width_mm)
    }

    /// 앱이 손가락으로 누른 serial로 창 옮기기를 청했다(xdg_toplevel.move, state.rs). 그 손가락이 아직 닿아 있으면
    /// 그 손가락의 터치 그랩으로 옮기고 참이다. 손가락의 serial이 아니면 거짓이다(포인터 그랩이 확인한다)
    pub(crate) fn touch_move_request(&mut self, surface: &ToplevelSurface, serial: Serial) -> bool {
        let Some(start_data) = self.touch_grab_start(surface.wl_surface(), serial) else {
            return false;
        };
        // 앱이 먼저 그 손가락으로 창을 잡았다. 가장자리 스와이프로 가로채면 끌던 창이 반쯤 옮겨진 채 남는다
        self.forget_swipe(start_data.slot);
        self.flush_touch_resampler(None);
        let (Some(touch), Some(window)) = (
            self.seat.get_touch(),
            self.window_for_surface(surface.wl_surface()),
        ) else {
            return true;
        };
        let Some(initial_window_location) =
            self.start_moving(surface, &window, start_data.location.x)
        else {
            return true;
        };
        let grab = TouchMoveSurfaceGrab {
            start_data,
            window: window.clone(),
            initial_window_location,
            zone_id: serial,
        };
        touch.set_grab(self, grab, serial);
        self.begin_zone_drag(serial, window, false);
        true
    }

    /// 앱이 손가락으로 누른 serial로 창 크기 조절을 청했다(xdg_toplevel.resize, state.rs). touch_move_request와 같다
    pub(crate) fn touch_resize_request(
        &mut self,
        surface: &ToplevelSurface,
        serial: Serial,
        edges: ResizeEdges,
    ) -> bool {
        let Some(start_data) = self.touch_grab_start(surface.wl_surface(), serial) else {
            return false;
        };
        self.forget_swipe(start_data.slot);
        self.flush_touch_resampler(None);
        let (Some(touch), Some(window)) = (
            self.seat.get_touch(),
            self.window_for_surface(surface.wl_surface()),
        ) else {
            return true;
        };
        let Some(initial_rect) = self.space.element_geometry(&window) else {
            return true;
        };
        if let Some(grab) = TouchResizeSurfaceGrab::start(start_data, window, edges, initial_rect) {
            touch.set_grab(self, grab, serial);
        }
        true
    }

    /// 그 serial로 누른 손가락이 아직 닿아 있고 청한 앱의 표면이 받는 중이면 그 손가락의 그랩 시작 정보. 포인터의
    /// check_grab(state.rs)과 같은 확인이다: 다른 앱이 남의 손가락으로 창을 끌지 못한다
    fn touch_grab_start(
        &self,
        surface: &WlSurface,
        serial: Serial,
    ) -> Option<GrabStartData<BuntState>> {
        let finger = self
            .touch
            .fingers
            .iter()
            .find(|finger| finger.serial == serial)?;
        if finger.route != Route::Client {
            return None;
        }
        let (focus, _) = finger.focus.as_ref()?;
        if !focus.id().same_client_as(&surface.id()) {
            return None;
        }
        Some(GrabStartData {
            focus: finger.focus.clone(),
            slot: finger.slot,
            location: finger.start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(id: u32) -> TouchSlot {
        TouchSlot::from(Some(id))
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn point(x: f64, y: f64) -> Point<f64, Logical> {
        Point::from((x, y))
    }

    /// QEMU 화면과 같은 1280×800 화면을 오른쪽(100, 0)에 둔다
    const SCREEN: (i32, i32, i32, i32) = (100, 0, 1280, 800);

    fn screen() -> Rectangle<i32, Logical> {
        let (x, y, w, h) = SCREEN;
        rect(x, y, w, h)
    }

    #[test]
    fn touches_land_where_the_screen_shows_them() {
        let output = screen();
        // 돌리지 않은 화면: 장치 좌표가 그대로 화면 좌표다
        let normal = native_size(Transform::Normal, output.size);
        assert_eq!(normal, Size::from((1280, 800)));
        assert_eq!(
            to_global(point(0.0, 0.0), Transform::Normal, output),
            point(100.0, 0.0)
        );
        assert_eq!(
            to_global(point(640.0, 400.0), Transform::Normal, output),
            point(740.0, 400.0)
        );
        // 세로 패널(800×1280)을 90° 돌려 가로로 쓴다: 패널의 왼쪽 위는 보이는 화면의 오른쪽 위다
        let portrait = native_size(Transform::_90, output.size);
        assert_eq!(portrait, Size::from((800, 1280)));
        assert_eq!(
            to_global(point(0.0, 0.0), Transform::_90, output),
            point(100.0 + 1279.0, 0.0)
        );
        assert_eq!(
            to_global(point(0.0, 1280.0), Transform::_90, output),
            point(100.0, 0.0)
        );
        assert_eq!(
            to_global(point(400.0, 640.0), Transform::_90, output),
            point(740.0, 400.0)
        );
        // 270°: 패널의 왼쪽 위는 보이는 화면의 왼쪽 아래다
        assert_eq!(
            to_global(point(0.0, 0.0), Transform::_270, output),
            point(100.0, 799.0)
        );
        assert_eq!(
            to_global(point(800.0, 0.0), Transform::_270, output),
            point(100.0, 0.0)
        );
        // 180°와 좌우 뒤집기
        assert_eq!(
            to_global(point(0.0, 0.0), Transform::_180, output),
            point(100.0 + 1279.0, 799.0)
        );
        assert_eq!(
            to_global(point(10.0, 20.0), Transform::Flipped, output),
            point(100.0 + 1270.0, 20.0)
        );
        // 가운데는 어떻게 돌려도 가운데다
        for transform in [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            let native = native_size(transform, output.size).to_f64();
            let center = point(native.w / 2.0, native.h / 2.0);
            assert_eq!(
                to_global(center, transform, output),
                point(740.0, 400.0),
                "{transform:?}"
            );
        }
    }

    #[test]
    fn touches_outside_the_panel_stay_on_the_screen() {
        let output = screen();
        // 보정이 어긋난 장치가 범위를 조금 넘겨 알린다
        assert_eq!(
            to_global(point(-3.0, 900.0), Transform::Normal, output),
            point(100.0, 799.0)
        );
        assert_eq!(
            to_global(point(1280.0, 800.0), Transform::Normal, output),
            point(100.0 + 1279.0, 799.0)
        );
        // 크기가 없는 화면에서도 멈추지 않는다 (clamp의 범위가 뒤집히면 panic이다)
        assert_eq!(
            to_global(point(5.0, 5.0), Transform::_90, rect(7, 9, 0, 0)),
            point(7.0, 9.0)
        );
    }

    #[test]
    fn built_in_panels_take_the_touches() {
        assert!(is_builtin("eDP-1"));
        assert!(is_builtin("DSI-1"));
        assert!(is_builtin("LVDS-2"));
        assert!(!is_builtin("HDMI-A-1"));
        assert!(!is_builtin("Virtual-1"));
        // 이름의 앞부분만 본다 (DP는 eDP가 아니다)
        assert!(!is_builtin("DP-1"));
    }

    fn hidden(dock: bool, menu_bar: bool) -> impl Fn(Bar) -> bool {
        move |bar| match bar {
            Bar::Dock => dock,
            Bar::MenuBar => menu_bar,
        }
    }

    fn begin(pos: Point<f64, Logical>, time: u32) -> Option<EdgeSwipe> {
        EdgeSwipe::begin(slot(0), pos, time, screen(), hidden(true, true))
    }

    #[test]
    fn swipes_start_in_the_band_of_a_hidden_bar() {
        // 아래 띠는 20px: 780 이상
        assert_eq!(
            begin(point(640.0, 780.0), 0).map(|s| s.bar),
            Some(Bar::Dock)
        );
        assert_eq!(
            begin(point(640.0, 799.9), 0).map(|s| s.bar),
            Some(Bar::Dock)
        );
        assert!(begin(point(640.0, 779.9), 0).is_none());
        // 위 띠는 24px: 24 미만
        assert_eq!(
            begin(point(640.0, 0.0), 0).map(|s| s.bar),
            Some(Bar::MenuBar)
        );
        assert_eq!(
            begin(point(640.0, 23.9), 0).map(|s| s.bar),
            Some(Bar::MenuBar)
        );
        assert!(begin(point(640.0, 24.0), 0).is_none());
        // 가로로는 화면 어디서나 (iPadOS도 Dock이 놓인 범위 밖에서 밀어도 나온다)
        assert!(begin(point(100.0, 790.0), 0).is_some());
        // 화면 밖과 다른 화면
        assert!(begin(point(99.0, 790.0), 0).is_none());
        assert!(begin(point(1380.0, 790.0), 0).is_none());
        // 숨지 않은 막대의 가장자리는 앱의 것이다
        let shown = |pos| EdgeSwipe::begin(slot(0), pos, 0, screen(), hidden(false, false));
        assert!(shown(point(640.0, 795.0)).is_none());
        assert!(shown(point(640.0, 5.0)).is_none());
        // Dock만 숨으면 위 가장자리는 앱의 것이다
        let dock_only = |pos| EdgeSwipe::begin(slot(0), pos, 0, screen(), hidden(true, false));
        assert!(dock_only(point(640.0, 5.0)).is_none());
        assert!(dock_only(point(640.0, 795.0)).is_some());
        // 두 띠가 겹치는 작은 화면에서는 위가 먼저다
        let tiny = EdgeSwipe::begin(
            slot(0),
            point(10.0, 10.0),
            0,
            rect(0, 0, 100, 30),
            hidden(true, true),
        );
        assert_eq!(tiny.map(|s| s.bar), Some(Bar::MenuBar));
    }

    #[test]
    fn a_short_swipe_reveals_the_dock() {
        let mut swipe = begin(point(640.0, 795.0), 1000).unwrap();
        // 문턱 안의 떨림은 아직 모른다
        assert_eq!(swipe.update(point(641.0, 790.0), 1030), Swipe::Undecided);
        // 천천히 끈다: 문턱은 넘었지만 거리와 빠르기가 모자란다 (20px / 200ms = 0.1px/ms)
        assert_eq!(swipe.update(point(642.0, 775.0), 1200), Swipe::Undecided);
        // 누른 자리에서 44px
        assert_eq!(swipe.update(point(643.0, 751.0), 1400), Swipe::Recognized);
    }

    #[test]
    fn a_short_swipe_reveals_the_menu_bar() {
        let mut swipe = begin(point(300.0, 2.0), 0).unwrap();
        assert_eq!(swipe.bar, Bar::MenuBar);
        assert_eq!(swipe.update(point(300.0, 30.0), 300), Swipe::Undecided);
        assert_eq!(swipe.update(point(300.0, 46.0), 400), Swipe::Recognized);
    }

    #[test]
    fn a_flick_reveals_before_the_distance() {
        let mut swipe = begin(point(640.0, 798.0), 0).unwrap();
        // 15px / 20ms = 0.75px/ms
        assert_eq!(swipe.update(point(640.0, 783.0), 20), Swipe::Recognized);
        // 빠르지만 문턱 안이면 아직 모른다
        let mut swipe = begin(point(640.0, 798.0), 0).unwrap();
        assert_eq!(swipe.update(point(640.0, 792.0), 5), Swipe::Undecided);
        // 같은 장치 시각(0ms)의 움직임은 빠르기를 재지 않는다 (0으로 나누지 않는다)
        let mut swipe = begin(point(640.0, 798.0), 0).unwrap();
        assert_eq!(swipe.update(point(640.0, 780.0), 0), Swipe::Undecided);
        assert_eq!(swipe.update(point(640.0, 750.0), 0), Swipe::Recognized);
    }

    #[test]
    fn sideways_and_outward_drags_stay_with_the_app() {
        // 가장자리를 따라 옆으로 끈다 (가로 스크롤)
        let mut swipe = begin(point(640.0, 795.0), 0).unwrap();
        assert_eq!(swipe.update(point(661.0, 790.0), 100), Swipe::Failed);
        // 대각선은 안쪽이 더 크면 된다
        let mut swipe = begin(point(640.0, 795.0), 0).unwrap();
        assert_eq!(swipe.update(point(670.0, 760.0), 200), Swipe::Undecided);
        assert_eq!(swipe.update(point(680.0, 750.0), 300), Swipe::Recognized);
        // 띠 위쪽에서 눌러 가장자리 쪽으로 끈다
        let mut swipe = begin(point(640.0, 781.0), 0).unwrap();
        assert_eq!(swipe.update(point(640.0, 792.0), 100), Swipe::Failed);
    }

    #[test]
    fn resting_at_the_edge_is_a_long_press() {
        // 0.5초 동안 문턱을 넘지 않았다
        let mut swipe = begin(point(640.0, 795.0), 0).unwrap();
        assert_eq!(swipe.update(point(641.0, 793.0), 499), Swipe::Undecided);
        assert_eq!(swipe.update(point(641.0, 793.0), 500), Swipe::Failed);
        // 그 전에 밀기 시작했으면 천천히 끌어도 된다
        let mut swipe = begin(point(640.0, 795.0), 0).unwrap();
        assert_eq!(swipe.update(point(640.0, 784.0), 300), Swipe::Undecided);
        assert_eq!(swipe.update(point(640.0, 770.0), 900), Swipe::Undecided);
        assert_eq!(swipe.update(point(640.0, 750.0), 1500), Swipe::Recognized);
    }

    #[test]
    fn thresholds_count_when_reached() {
        // 문턱(10px)을 꼭 채우고 빠르기가 꼭 0.5px/ms면 꺼낸다
        let mut swipe = begin(point(640.0, 798.0), 0).unwrap();
        assert_eq!(swipe.update(point(640.0, 788.0), 20), Swipe::Recognized);
        // 문턱에 조금 모자라면 빨라도 아직 모른다
        let mut swipe = begin(point(640.0, 798.0), 0).unwrap();
        assert_eq!(swipe.update(point(640.0, 788.5), 1), Swipe::Undecided);
        // 문턱은 넘었지만 빠르기가 조금 모자란다 (10px / 21ms)
        let mut swipe = begin(point(640.0, 798.0), 0).unwrap();
        assert_eq!(swipe.update(point(640.0, 788.0), 21), Swipe::Undecided);
        // 옆으로 꼭 10px, 바깥으로 꼭 10px은 아직 실패가 아니다
        let mut swipe = begin(point(640.0, 785.0), 0).unwrap();
        assert_eq!(swipe.update(point(650.0, 795.0), 100), Swipe::Undecided);
        assert_eq!(swipe.update(point(650.1, 795.1), 110), Swipe::Failed);
        // 옆과 안쪽이 같으면 안쪽으로 본다
        let mut swipe = begin(point(640.0, 795.0), 0).unwrap();
        assert_eq!(swipe.update(point(670.0, 765.0), 300), Swipe::Undecided);
    }

    #[test]
    fn broken_device_values_do_not_stop_the_compositor() {
        // libinput이 주지 않는 값이지만, 들어와도 panic하지 않고 화면 밖 자리로 남아 아무 표면도 받지 않는다
        let pos = to_global(point(f64::NAN, 5.0), Transform::Normal, screen());
        assert!(pos.x.is_nan());
        assert_eq!(pos.y, 5.0);
        assert!(EdgeSwipe::begin(slot(0), pos, 0, screen(), hidden(true, true)).is_none());
        let mut swipe = begin(point(640.0, 795.0), 0).unwrap();
        assert_eq!(
            swipe.update(point(f64::NAN, f64::NAN), 10),
            Swipe::Undecided
        );
    }

    #[test]
    fn device_time_wraps_around() {
        // u32 ms 시각이 49.7일마다 넘친다
        let mut swipe = begin(point(640.0, 798.0), u32::MAX - 10).unwrap();
        // 31ms 뒤에 20px
        assert_eq!(swipe.update(point(640.0, 778.0), 20), Swipe::Recognized);
    }

    #[test]
    fn resampler_coalesces_two_packet_burst_and_interpolates_at_vblank() {
        let interval = Duration::from_nanos(8_333_333); // 120Hz (latency = 6_249us)
        let t0 = Instant::now();
        let mut resampler = TouchResampler::new(slot(0), point(500.0, 600.0), 10_000, 10, t0, None);
        assert!(!resampler.has_pending());

        // 한 VBlank 안에 2개의 SPI 패킷이 몰려 들어온다 (14ms -> y=560, 18ms -> y=520)
        resampler.push_sample(
            point(500.0, 560.0),
            14_000,
            t0 + Duration::from_micros(4_000),
        );
        resampler.push_sample(
            point(500.0, 520.0),
            18_000,
            t0 + Duration::from_micros(8_000),
        );
        assert!(resampler.has_pending());

        // VBlank 1 (t0 + 8.333ms => target = 18_333 - 6_249 = 12_084us, [10_000..14_000] 구간 중간)
        let (_, p1, ms1) = resampler
            .sample_at_tick(t0 + interval, interval)
            .expect("interpolated sample");
        assert!((p1.y - 579.16).abs() < 0.1, "got y={}", p1.y);
        assert_eq!(ms1, 12);
        // 아직 18_000us 표본까지 남은 궤적이 있으므로 대기 상태 유지
        assert!(resampler.has_pending());

        // 반 프레임 미만의 중복 보조 타이머 호출은 무시한다
        assert!(
            resampler
                .sample_at_tick(t0 + interval + Duration::from_millis(2), interval)
                .is_none()
        );
    }

    #[test]
    fn resampler_bridges_zero_packet_gap_without_stop_overshoot() {
        let interval = Duration::from_nanos(8_333_333);
        let t0 = Instant::now();
        // 1px/ms 속도로 위로 스크롤 중이지만 패킷이 지터로 [0, 7.5ms], [빈 VBlank], [17.0ms, 24.5ms]로 도착
        let mut resampler = TouchResampler::new(slot(0), point(200.0, 500.0), 0, 0, t0, None);
        resampler.push_sample(
            point(200.0, 492.5),
            7_500,
            t0 + Duration::from_micros(7_500),
        );

        // VBlank 1 (8.333ms): target = 2_084us -> y ≈ 497.92
        let (_, p1, _) = resampler.sample_at_tick(t0 + interval, interval).unwrap();
        assert!((p1.y - 497.916).abs() < 0.05);

        // VBlank 2 (16.666ms): 새 패킷이 0개 도착했어도 남은 실제 궤적(497.92 -> 492.5)을 전진해 0px 멈춤을 막고,
        // 실제 손가락 위치(492.5)를 절대 넘어가지 않는다(오버슈트 0)
        let (_, p2, _) = resampler
            .sample_at_tick(t0 + interval * 2, interval)
            .unwrap();
        assert_eq!(p2, point(200.0, 492.5));
        assert!(!resampler.has_pending());

        // 손가락이 그대로 멈춰 있으면 다음 VBlank에서는 아무 이벤트도 보내지 않는다
        assert!(
            resampler
                .sample_at_tick(t0 + interval * 3, interval)
                .is_none()
        );
    }

    #[test]
    fn resampler_flushes_exact_final_position_before_touch_up_or_second_finger() {
        let t0 = Instant::now();
        let mut resampler = TouchResampler::new(slot(0), point(100.0, 300.0), 20_000, 20, t0, None);
        resampler.push_sample(
            point(100.0, 260.0),
            26_000,
            t0 + Duration::from_micros(6_000),
        );

        // VBlank 전에 손가락을 떼면(27ms) 마지막 원시 좌표(260.0)와 단조 증가 시각(26ms)을 정확히 비운다
        let flushed = resampler.take_final_unemitted(Some(27));
        assert_eq!(flushed, Some((slot(0), point(100.0, 260.0), 26)));
        assert!(!resampler.has_pending());
        assert!(resampler.take_final_unemitted(Some(27)).is_none());
    }

    #[test]
    fn resampler_drops_out_of_order_stale_samples_and_handles_same_ts_wrap() {
        let interval = Duration::from_millis(8);
        let t0 = Instant::now();
        let wrap_base_us = (u64::from(u32::MAX) - 4) * 1_000;
        let wrap_base_ms = (wrap_base_us / 1_000) as u32;
        let mut resampler = TouchResampler::new(
            slot(0),
            point(10.0, 100.0),
            wrap_base_us,
            wrap_base_ms,
            t0,
            None,
        );

        // 같은 타임스탬프로 3개 이상 연속 패킷이 와도 마지막 좌표를 잃지 않는다
        resampler.push_sample(point(10.0, 90.0), wrap_base_us, t0);
        resampler.push_sample(point(10.0, 85.0), wrap_base_us, t0);
        assert!(resampler.has_pending());
        assert_eq!(resampler.latest().pos, point(10.0, 85.0));

        // 최신 표본(10ms, y=80) 뒤에 50ms 이내의 과거 표본(9.5ms, y=95)이 늦게 도착하면 버려 궤적 역전을 막는다
        resampler.push_sample(
            point(10.0, 80.0),
            wrap_base_us + 10_000,
            t0 + Duration::from_millis(10),
        );
        resampler.push_sample(
            point(10.0, 95.0),
            wrap_base_us + 9_500,
            t0 + Duration::from_millis(10),
        );
        let (_, pos, time_ms) = resampler
            .sample_at_tick(t0 + Duration::from_millis(18), interval)
            .unwrap();
        assert_eq!(pos, point(10.0, 80.0));
        // (u32::MAX - 4) + 10ms = 5 (u32 순환 뒤의 정상 시각)
        assert_eq!(time_ms, 5);
    }

    #[test]
    fn resampler_same_timestamp_replacement_after_partial_interpolation_never_reverses() {
        let interval = Duration::from_millis(8);
        let t0 = Instant::now();
        let mut resampler = TouchResampler::new(slot(0), point(0.0, 0.0), 0, 0, t0, None);
        resampler.push_sample(point(100.0, 0.0), 20_000, t0 + Duration::from_millis(20));

        // target = 20ms - 6ms(lag) = 14ms -> 0..100의 70%인 x=70을 부분 보간 출력
        let (_, pos1, ms1) = resampler
            .sample_at_tick(t0 + Duration::from_millis(20), interval)
            .unwrap();
        assert!((pos1.x - 70.0).abs() < 0.01, "pos1={pos1:?}");
        assert_eq!(ms1, 14);

        // 같은 시각(20ms) 보정 패킷(x=75)이 들어와도 이미 내보낸 기준점(14ms, x=70)을 보존해 뒤로 가지 않는다
        resampler.push_sample(point(75.0, 0.0), 20_000, t0 + Duration::from_millis(20));
        let (_, pos2, ms2) = resampler
            .sample_at_tick(t0 + Duration::from_millis(24), interval)
            .unwrap();
        assert!(
            pos2.x >= pos1.x && pos2.x <= 75.0,
            "same-timestamp replacement reversed trajectory: {pos1:?} -> {pos2:?}"
        );
        assert_eq!(ms2, 18);
    }

    #[test]
    fn resampler_backward_clock_jump_never_regresses_client_timestamp() {
        let interval = Duration::from_millis(8);
        let t0 = Instant::now();
        let mut resampler =
            TouchResampler::new(slot(0), point(0.0, 100.0), 10_000_000, 10_000, t0, None);
        resampler.push_sample(
            point(0.0, 80.0),
            10_010_000,
            t0 + Duration::from_millis(10),
        );
        let (_, _, ms1) = resampler
            .sample_at_tick(t0 + Duration::from_millis(18), interval)
            .unwrap();
        assert_eq!(ms1, 10_010);

        // 장치 시계가 100ms 뒤로 점프해도(>50ms) 클라이언트 시각은 10_010ms보다 뒤로 가지 않는다
        resampler.push_sample(
            point(0.0, 60.0),
            9_900_000,
            t0 + Duration::from_millis(20),
        );
        let (_, pos2, ms2) = resampler
            .sample_at_tick(t0 + Duration::from_millis(28), interval)
            .unwrap();
        assert_eq!(pos2, point(0.0, 60.0));
        assert_eq!(ms2, 10_010);
    }

    #[test]
    fn touch_sequence_client_timestamps_stay_monotonic_across_up_second_finger_and_fallback() {
        let mut touch = Touch::default();
        assert_eq!(touch.next_client_time_ms(10_000), 10_000);
        // 리샘플된 motion이 10_012ms로 나간 뒤 더 이른 raw 시각의 up / 둘째 손가락 down / 직접 motion이 와도 단조 유지
        assert_eq!(touch.next_client_time_ms(10_012), 10_012);
        assert_eq!(touch.next_client_time_ms(10_005), 10_012);
        assert_eq!(touch.next_client_time_ms(9_990), 10_012);
        assert_eq!(touch.next_client_time_ms(10_020), 10_020);
        // 시퀀스가 끝나면 다음 제스처에서 새 기준 시각을 받을 수 있다
        touch.last_client_time_ms = None;
        assert_eq!(touch.next_client_time_ms(500), 500);
    }

    #[test]
    fn resampler_detects_mapping_change_on_rotation_or_resize() {
        let output = Output::new(
            "DSI-1".into(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
            },
        );
        let mapping_normal = TouchMapping {
            output: output.clone(),
            geo: Rectangle::new((0, 0).into(), (1472, 920).into()),
            transform: Transform::Normal,
            mirror_source: None,
        };
        let mapping_rotated = TouchMapping {
            output,
            geo: Rectangle::new((0, 0).into(), (920, 1472).into()),
            transform: Transform::_90,
            mirror_source: None,
        };
        let t0 = Instant::now();
        let resampler = TouchResampler::new(
            slot(0),
            point(100.0, 100.0),
            1_000,
            1,
            t0,
            Some(mapping_normal.clone()),
        );
        assert!(resampler.mapping_matches(Some(&mapping_normal)));
        assert!(!resampler.mapping_matches(Some(&mapping_rotated)));
        assert!(!resampler.mapping_matches(None));
    }

    #[test]
    fn resampler_overflow_after_partial_interpolation_never_reverses() {
        let interval = Duration::from_millis(8); // latency = 6ms
        let t0 = Instant::now();
        let mut resampler = TouchResampler::new(slot(0), point(0.0, 0.0), 0, 0, t0, None);
        resampler.push_sample(point(0.0, 100.0), 5_000, t0 + Duration::from_millis(5));

        // 10ms 틱 => target = 4ms => y = 80.0 (0ms..5ms 구간 중간까지 이미 내보냄)
        let (_, p1, _) = resampler
            .sample_at_tick(t0 + Duration::from_millis(10), interval)
            .unwrap();
        assert!((p1.y - 80.0).abs() < 1e-6);

        // 이후 7개 표본이 몰려 버퍼(CAP=8)가 넘쳐도 이미 내보낸(4ms, 80.0)을 기준점으로 고정하므로 역전(80 -> 75)이 없다
        for step in 0..7u64 {
            let hw_us = 16_000 + step * 300;
            resampler.push_sample(
                point(0.0, 100.0),
                hw_us,
                t0 + Duration::from_micros(hw_us),
            );
        }
        let (_, p2, _) = resampler
            .sample_at_tick(t0 + Duration::from_millis(18), interval)
            .unwrap();
        assert!(p2.y >= p1.y && p2.y <= 100.0, "p1={} p2={}", p1.y, p2.y);
    }

    #[test]
    fn resampler_preserves_anchor_under_burst_overflow_and_ignores_nan() {
        let interval = Duration::from_millis(8);
        let t0 = Instant::now();
        let mut resampler = TouchResampler::new(slot(0), point(0.0, 0.0), 0, 0, t0, None);
        resampler.push_sample(point(f64::NAN, 50.0), 1_000, t0 + Duration::from_millis(1));
        assert!(!resampler.has_pending());

        // 한 프레임 안에 RESAMPLE_HISTORY_CAP(8)보다 많은 12개 표본이 들어와도 시작 기준점(0us)을 잃지 않는다
        for step in 1..=12u64 {
            resampler.push_sample(
                point(0.0, step as f64 * 10.0),
                step * 500,
                t0 + Duration::from_micros(step * 500),
            );
        }
        assert_eq!(resampler.samples[0].hw_us, 0);
        let (_, pos, _) = resampler
            .sample_at_tick(t0 + Duration::from_millis(8), interval)
            .unwrap();
        assert!(pos.y > 0.0 && pos.y <= 120.0);
    }

    #[test]
    fn revealed_bars_stay_until_touched_elsewhere() {
        let mut touch = Touch::default();
        assert!(!touch.keeps_bar(Bar::Dock, true));
        touch.held = [true, true];
        // Dock을 누른 손가락: 메뉴 막대는 놓고 Dock은 그 손가락을 뗄 때 놓는다
        assert_eq!(touch.touched(Some(Bar::Dock)), (Some(Bar::Dock), true));
        assert_eq!(touch.held, [false, true]);
        assert!(touch.keeps_bar(Bar::Dock, true));
        assert!(!touch.keeps_bar(Bar::MenuBar, true));
        // 다시 눌러도 놓을 것이 없다
        assert_eq!(touch.touched(Some(Bar::Dock)), (Some(Bar::Dock), false));
        // 막대 밖을 누르면 놓는다
        assert_eq!(touch.touched(None), (None, true));
        assert_eq!(touch.held, [false, false]);
        // 꺼내 두지 않은 막대를 누르면 아무것도 하지 않는다
        assert_eq!(touch.touched(Some(Bar::MenuBar)), (None, false));
    }

    #[test]
    fn bars_that_nothing_covers_are_let_go() {
        let mut touch = Touch::default();
        touch.held[Bar::Dock.index()] = true;
        // 앞의 창이 최대화를 풀었다: 막대는 그대로 보이고, 다시 최대화해도 붙든 채 남지 않는다
        assert!(!touch.keeps_bar(Bar::Dock, false));
        assert!(!touch.keeps_bar(Bar::Dock, true));
    }

    #[test]
    fn moving_the_pointer_hands_the_bars_back() {
        let mut touch = Touch {
            pointer_idle: true,
            held: [true, false],
            ..Touch::default()
        };
        assert!(touch.pointer_idle());
        touch.pointer_moved();
        assert!(!touch.pointer_idle());
        assert_eq!(touch.held, [false, false]);
    }

    /// 실제 Wayland 클라이언트로 손가락마다의 표면과 앱 하나만 거두기를 본다. 컴포지터(BuntState)는 GPU와 seat 장치가
    /// 있어야 떠서, smithay의 seat과 이 모듈의 그랩만 가진 작은 서버를 띄운다
    mod wire {
        use std::{os::unix::net::UnixStream, sync::Arc};

        use smithay::{
            delegate_compositor, delegate_seat,
            input::{SeatState, touch::TouchHandle},
            reexports::wayland_server::{
                Client, Display,
                backend::{ClientData, ClientId, DisconnectReason},
            },
            wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState},
        };
        use wayland_client::{
            Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
            protocol::{wl_compositor, wl_registry, wl_seat, wl_surface, wl_touch},
        };

        use super::*;

        struct WireServer {
            compositor: CompositorState,
            seat_state: SeatState<WireServer>,
            /// 클라이언트가 만든 표면 (만든 차례)
            surfaces: Vec<WlSurface>,
        }

        #[derive(Default)]
        struct WireClientData {
            compositor: CompositorClientState,
        }

        impl ClientData for WireClientData {
            fn initialized(&self, _client_id: ClientId) {}
            fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
        }

        impl CompositorHandler for WireServer {
            fn compositor_state(&mut self) -> &mut CompositorState {
                &mut self.compositor
            }

            fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
                &client.get_data::<WireClientData>().unwrap().compositor
            }

            fn new_surface(&mut self, surface: &WlSurface) {
                self.surfaces.push(surface.clone());
            }

            fn commit(&mut self, _surface: &WlSurface) {}
        }

        impl SeatHandler for WireServer {
            type KeyboardFocus = WlSurface;
            type PointerFocus = WlSurface;
            type TouchFocus = WlSurface;

            fn seat_state(&mut self) -> &mut SeatState<Self> {
                &mut self.seat_state
            }
        }

        delegate_compositor!(WireServer);
        delegate_seat!(WireServer);

        /// 클라이언트가 받은 wl_touch 이벤트 (손가락 번호)
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Touched {
            Down(i32),
            Motion(i32),
            Up(i32),
            Frame,
            Cancel,
        }

        #[derive(Default)]
        struct Recorded {
            globals: Vec<(u32, String, u32)>,
            touched: Vec<Touched>,
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for Recorded {
            fn event(
                state: &mut Self,
                _registry: &wl_registry::WlRegistry,
                event: wl_registry::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                if let wl_registry::Event::Global {
                    name,
                    interface,
                    version,
                } = event
                {
                    state.globals.push((name, interface, version));
                }
            }
        }

        impl Dispatch<wl_touch::WlTouch, ()> for Recorded {
            fn event(
                state: &mut Self,
                _touch: &wl_touch::WlTouch,
                event: wl_touch::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                let touched = match event {
                    wl_touch::Event::Down { id, .. } => Touched::Down(id),
                    wl_touch::Event::Motion { id, .. } => Touched::Motion(id),
                    wl_touch::Event::Up { id, .. } => Touched::Up(id),
                    wl_touch::Event::Frame => Touched::Frame,
                    wl_touch::Event::Cancel => Touched::Cancel,
                    _ => return,
                };
                state.touched.push(touched);
            }
        }

        delegate_noop!(Recorded: wl_compositor::WlCompositor);
        delegate_noop!(Recorded: ignore wl_surface::WlSurface);
        delegate_noop!(Recorded: ignore wl_seat::WlSeat);

        struct WireClient {
            conn: Connection,
            queue: EventQueue<Recorded>,
            data: Recorded,
        }

        impl WireClient {
            fn read(&mut self) {
                if let Some(guard) = self.conn.prepare_read() {
                    // 읽을 것이 없으면 WouldBlock이다 (소켓을 막지 않게 열었다)
                    let _ = guard.read();
                }
                let _ = self.queue.dispatch_pending(&mut self.data);
            }
        }

        /// 서버 하나와 클라이언트들. 클라이언트마다 표면 하나와 wl_touch 하나를 만든다
        struct World {
            display: Display<WireServer>,
            server: WireServer,
            touch: TouchHandle<WireServer>,
            seat: Seat<WireServer>,
            clients: Vec<WireClient>,
        }

        impl World {
            /// `ours`면 이 모듈의 기본 그랩을, 아니면 smithay의 기본 그랩(seat.add_touch)을 쓴다
            fn new(ours: bool) -> Self {
                let display = Display::<WireServer>::new().expect("wayland display");
                let dh = display.handle();
                let mut server = WireServer {
                    compositor: CompositorState::new::<WireServer>(&dh),
                    seat_state: SeatState::new(),
                    surfaces: Vec::new(),
                };
                let mut seat = server.seat_state.new_wl_seat(&dh, "seat0");
                let touch = if ours {
                    seat.add_touch_with_default_grab(default_grab::<WireServer>)
                } else {
                    seat.add_touch()
                };
                Self {
                    display,
                    server,
                    touch,
                    seat,
                    clients: Vec::new(),
                }
            }

            /// 보낸 요청과 이벤트를 다 처리할 때까지 서버와 클라이언트를 번갈아 돌린다
            fn pump(&mut self) {
                for _ in 0..6 {
                    for client in &mut self.clients {
                        let _ = client.conn.flush();
                    }
                    self.display
                        .dispatch_clients(&mut self.server)
                        .expect("server dispatch");
                    self.display.flush_clients().expect("server flush");
                    for client in &mut self.clients {
                        client.read();
                    }
                }
            }

            /// 클라이언트를 붙여 표면과 wl_touch를 만든다. 서버 쪽 표면을 돌려준다
            fn connect(&mut self) -> (usize, WlSurface) {
                let (ours, theirs) = UnixStream::pair().expect("socket pair");
                ours.set_nonblocking(true).unwrap();
                theirs.set_nonblocking(true).unwrap();
                self.display
                    .handle()
                    .insert_client(ours, Arc::new(WireClientData::default()))
                    .expect("insert client");
                let conn = Connection::from_socket(theirs).expect("client connection");
                let queue = conn.new_event_queue();
                let qh = queue.handle();
                let registry = conn.display().get_registry(&qh, ());
                self.clients.push(WireClient {
                    conn,
                    queue,
                    data: Recorded::default(),
                });
                let index = self.clients.len() - 1;
                self.pump();
                let global = |interface: &str, version: u32| {
                    let (name, _, offered) = self.clients[index]
                        .data
                        .globals
                        .iter()
                        .find(|(_, name, _)| name == interface)
                        .cloned()
                        .unwrap_or_else(|| panic!("no {interface}"));
                    (name, version.min(offered))
                };
                let (name, version) = global("wl_compositor", 4);
                let compositor: wl_compositor::WlCompositor = registry.bind(name, version, &qh, ());
                let (name, version) = global("wl_seat", 7);
                let seat: wl_seat::WlSeat = registry.bind(name, version, &qh, ());
                let _surface = compositor.create_surface(&qh, ());
                let _touch = seat.get_touch(&qh, ());
                self.pump();
                let surface = self.server.surfaces.last().cloned().expect("a surface");
                (index, surface)
            }

            /// 그 클라이언트가 받은 터치 이벤트 (받은 뒤 비운다)
            fn take(&mut self, client: usize) -> Vec<Touched> {
                std::mem::take(&mut self.clients[client].data.touched)
            }

            fn down(&mut self, id: u32, surface: &WlSurface, at: (f64, f64)) -> Serial {
                let serial = SERIAL_COUNTER.next_serial();
                self.touch.down(
                    &mut self.server,
                    Some((surface.clone(), Point::default())),
                    &DownEvent {
                        slot: slot(id),
                        location: at.into(),
                        serial,
                        time: 0,
                    },
                );
                serial
            }

            fn motion(&mut self, id: u32, at: (f64, f64)) {
                self.touch.motion(
                    &mut self.server,
                    None,
                    &MotionEvent {
                        slot: slot(id),
                        location: at.into(),
                        time: 0,
                    },
                );
            }

            fn up(&mut self, id: u32) {
                self.touch.up(
                    &mut self.server,
                    &UpEvent {
                        slot: slot(id),
                        serial: SERIAL_COUNTER.next_serial(),
                        time: 0,
                    },
                );
            }

            fn frame(&mut self) {
                self.touch.frame(&mut self.server);
                self.pump();
            }

            /// touch.rs의 cancel_fingers처럼 거둔다
            fn cancel(&mut self, fingers: Vec<(TouchSlot, Point<f64, Logical>, WlSurface)>) {
                let grab = CancelGrab::new(self.seat.clone(), fingers, None);
                self.touch
                    .set_grab(&mut self.server, grab, SERIAL_COUNTER.next_serial());
                self.touch.cancel(&mut self.server);
                self.pump();
            }

            fn cancel_preserving(
                &mut self,
                fingers: Vec<(TouchSlot, Point<f64, Logical>, WlSurface)>,
                restore: Option<(Serial, GrabStartData<WireServer>, Vec<TouchSlot>)>,
            ) {
                let grab = CancelGrab::new(self.seat.clone(), fingers, restore);
                self.touch
                    .set_grab(&mut self.server, grab, SERIAL_COUNTER.next_serial());
                self.touch.cancel(&mut self.server);
                self.pump();
            }
        }

        use Touched::{Cancel, Down, Frame, Motion, Up};

        #[test]
        fn each_finger_reaches_its_own_app_and_one_app_can_be_cancelled() {
            let mut world = World::new(true);
            let (a, surface_a) = world.connect();
            let (b, surface_b) = world.connect();
            // 두 손가락이 두 앱을 누른다: 손가락마다 제 표면이 받는다
            let first = world.down(0, &surface_a, (10.0, 10.0));
            world.down(1, &surface_b, (500.0, 10.0));
            world.frame();
            assert_eq!(world.take(a), [Down(0), Frame]);
            assert_eq!(world.take(b), [Down(1), Frame]);
            // 첫 손가락의 serial로 앱이 끌어 놓기를 시작할 수 있다 (smithay가 has_grab으로 본다)
            assert!(world.touch.has_grab(first));
            world.motion(0, (12.0, 12.0));
            world.motion(1, (502.0, 12.0));
            world.frame();
            assert_eq!(world.take(a), [Motion(0), Frame]);
            assert_eq!(world.take(b), [Motion(1), Frame]);
            // frame을 보낸 뒤 앱 A만 거둔다
            world.cancel(vec![(slot(0), (12.0, 12.0).into(), surface_a.clone())]);
            assert_eq!(world.take(a), [Cancel]);
            assert_eq!(world.take(b), []);
            // 거둔 손가락은 아무에게도 가지 않고, 다른 앱의 손가락은 그대로다
            world.motion(0, (14.0, 14.0));
            world.motion(1, (504.0, 14.0));
            world.frame();
            assert_eq!(world.take(a), []);
            assert_eq!(world.take(b), [Motion(1), Frame]);
            world.up(0);
            world.up(1);
            world.frame();
            assert_eq!(world.take(a), []);
            assert_eq!(world.take(b), [Up(1), Frame]);
            // 거둔 앱도 다음 손가락은 받는다 (seq가 smithay의 셈 그대로다)
            world.down(0, &surface_a, (20.0, 20.0));
            world.frame();
            assert_eq!(world.take(a), [Down(0), Frame]);
        }

        #[test]
        fn the_implicit_grab_lasts_until_its_fingers_lift() {
            let mut world = World::new(true);
            let (a, surface_a) = world.connect();
            let first = world.down(0, &surface_a, (10.0, 10.0));
            world.down(1, &surface_a, (30.0, 10.0));
            world.frame();
            assert_eq!(world.take(a), [Down(0), Down(1), Frame]);
            // 첫 손가락을 떼도 둘째 손가락이 닿아 있는 동안은 그랩이 남는다
            world.up(0);
            world.frame();
            assert!(world.touch.has_grab(first));
            world.up(1);
            world.frame();
            assert_eq!(world.take(a), [Up(0), Frame, Up(1), Frame]);
            assert!(!world.touch.is_grabbed());
        }

        #[test]
        fn cancelling_one_app_ends_all_of_its_fingers_once() {
            let mut world = World::new(true);
            let (a, surface_a) = world.connect();
            world.down(0, &surface_a, (10.0, 10.0));
            world.down(1, &surface_a, (30.0, 10.0));
            world.frame();
            world.take(a);
            // 같은 앱의 손가락 둘을 거두면 wl_touch.cancel은 한 번 간다
            world.cancel(vec![
                (slot(0), (10.0, 10.0).into(), surface_a.clone()),
                (slot(1), (30.0, 10.0).into(), surface_a.clone()),
            ]);
            assert_eq!(world.take(a), [Cancel]);
            world.up(0);
            world.up(1);
            world.frame();
            assert_eq!(world.take(a), []);
        }

        #[test]
        fn cancel_grab_preserves_implicit_grab_for_remaining_client_fingers() {
            let mut world = World::new(true);
            let (a, surface_a) = world.connect();
            let (b, surface_b) = world.connect();
            world.down(0, &surface_a, (10.0, 10.0));
            let second = world.down(1, &surface_b, (500.0, 10.0));
            world.frame();
            world.take(a);
            world.take(b);
            let restore = (
                second,
                GrabStartData {
                    focus: Some((surface_b.clone(), Point::default())),
                    slot: slot(1),
                    location: (500.0, 10.0).into(),
                },
                vec![slot(1)],
            );
            world.cancel_preserving(
                vec![(slot(0), (10.0, 10.0).into(), surface_a.clone())],
                Some(restore),
            );
            assert_eq!(world.take(a), [Cancel]);
            assert_eq!(world.take(b), []);
            assert!(world.touch.has_grab(second));
            world.motion(1, (510.0, 12.0));
            world.frame();
            assert_eq!(world.take(b), [Motion(1), Frame]);
            world.up(1);
            world.frame();
            assert_eq!(world.take(b), [Up(1), Frame]);
            assert!(!world.touch.is_grabbed());
        }

        /// smithay 0.7의 기본 그랩이 하는 것. 이 시험이 깨지면 smithay가 바뀐 것이니 PerSlotGrab과 CancelGrab이 아직
        /// 필요한지 다시 본다
        #[test]
        fn smithay_0_7_touch_defaults_need_our_grabs() {
            let mut world = World::new(false);
            let (a, surface_a) = world.connect();
            let (b, surface_b) = world.connect();
            world.down(0, &surface_a, (10.0, 10.0));
            world.down(1, &surface_b, (500.0, 10.0));
            world.frame();
            // 둘째 손가락도 첫 손가락의 표면(앱 A)으로 간다
            assert_eq!(world.take(a), [Down(0), Down(1), Frame]);
            assert_eq!(world.take(b), []);
            world.motion(0, (12.0, 12.0));
            world.frame();
            assert_eq!(world.take(a), [Motion(0), Frame]);
            // frame을 보낸 뒤의 TouchHandle::cancel은 아무것도 보내지 않는다
            world.touch.cancel(&mut world.server);
            world.pump();
            assert_eq!(world.take(a), []);
        }
    }

    #[test]
    fn side_edge_pull_only_active_in_lower_55_percent_and_distinguishes_short_vs_long() {
        let scr = Rectangle::new((0, 0).into(), (1472, 920).into());
        // Upper 45% (y < 414) must be ignored
        assert!(SideEdgePull::begin(slot(0), (5.0, 200.0).into(), 0, scr).is_none());
        assert!(SideEdgePull::begin(slot(0), (1468.0, 410.0).into(), 0, scr).is_none());
        // Bottom Dock band (y >= 900) must be ignored
        assert!(SideEdgePull::begin(slot(0), (5.0, 905.0).into(), 0, scr).is_none());
        // Center of screen must be ignored
        assert!(SideEdgePull::begin(slot(0), (300.0, 600.0).into(), 0, scr).is_none());

        // Left edge short pull -> RecognizedShort, then continuing inward -> RecognizedLong
        let mut left = SideEdgePull::begin(slot(0), (6.0, 650.0).into(), 100, scr)
            .expect("lower-left bezel starts pull");
        assert_eq!(left.side, crate::osk::SideEdge::Left);
        assert_eq!(left.update((20.0, 652.0).into(), 150), SidePullVerdict::Undecided);
        assert_eq!(left.update((56.0, 654.0).into(), 220), SidePullVerdict::RecognizedShort);
        assert_eq!(left.update((100.0, 655.0).into(), 260), SidePullVerdict::Undecided);
        assert_eq!(left.update((148.0, 655.0).into(), 300), SidePullVerdict::RecognizedLong);

        // Right edge vertical scroll fails cleanly
        let mut right = SideEdgePull::begin(slot(1), (1466.0, 700.0).into(), 100, scr)
            .expect("lower-right bezel starts pull");
        assert_eq!(right.side, crate::osk::SideEdge::Right);
        assert_eq!(right.update((1462.0, 730.0).into(), 160), SidePullVerdict::Failed);
    }

    #[test]
    fn side_edge_pull_scales_thresholds_with_physical_mm_across_dpi() {
        // TB375FC 273×171 mm at 1.5x (1963×1227 logical) vs 2.0x (1472×920 logical)
        let (band_15, short_15, long_15, vel_15) = side_edge_thresholds_px(1963, 273);
        let (band_20, short_20, long_20, vel_20) = side_edge_thresholds_px(1472, 273);
        // 4mm / 10mm / 24mm / 0.09 mm/ms at 7.19 px/mm (1.5x) vs 5.39 px/mm (2.0x)
        assert!((band_15 - 28.76).abs() < 0.2);
        assert!((short_15 - 71.90).abs() < 0.2);
        assert!((long_15 - 172.57).abs() < 0.3);
        assert!((vel_15 - 0.647).abs() < 0.01);
        assert!((band_20 - 21.57).abs() < 0.2);
        assert!((short_20 - 53.92).abs() < 0.2);
        assert!((long_20 - 129.41).abs() < 0.3);
        assert!((vel_20 - 0.485).abs() < 0.01);

        // At 1.5x, x = 25 is inside the 4mm edge band (~28.8px), whereas 22px fallback would miss it
        let scr_15 = Rectangle::new((0, 0).into(), (1963, 1227).into());
        let mut pull = SideEdgePull::begin_with_physical_width(
            slot(0),
            (25.0, 900.0).into(),
            100,
            scr_15,
            273,
        )
        .expect("25px is inside 4mm bezel band at 1.5x");
        // Moving 55px (~7.6mm) slowly must remain Undecided at 1.5x (short threshold is ~71.9px)
        assert_eq!(pull.update((80.0, 900.0).into(), 400), SidePullVerdict::Undecided);
        // Moving 75px (~10.4mm) triggers RecognizedShort
        assert_eq!(pull.update((100.0, 900.0).into(), 500), SidePullVerdict::RecognizedShort);
        // Moving 175px (~24.3mm) triggers RecognizedLong
        assert_eq!(pull.update((200.0, 900.0).into(), 700), SidePullVerdict::RecognizedLong);

        // Scale-invariant velocity: 8mm over 100ms (0.08 mm/ms < 0.09 mm/ms) stays Undecided at BOTH 1.5x & 2.0x,
        // while 9.5mm over 100ms (0.095 mm/ms >= 0.09 mm/ms) claims at BOTH scales and in portrait (1227px / 171mm).
        for (scr, phys_w) in [
            (Rectangle::new((0, 0).into(), (1963, 1227).into()), 273),
            (Rectangle::new((0, 0).into(), (1472, 920).into()), 273),
            (Rectangle::new((0, 0).into(), (1227, 1963).into()), 171),
        ] {
            let px_per_mm = f64::from(scr.size.w) / f64::from(phys_w);
            let y = f64::from(scr.size.h) * 0.7;
            let mut slow_8mm =
                SideEdgePull::begin_with_physical_width(slot(2), (5.0, y).into(), 0, scr, phys_w)
                    .unwrap();
            assert_eq!(
                slow_8mm.update((5.0 + 8.0 * px_per_mm, y).into(), 100),
                SidePullVerdict::Undecided
            );
            let mut fast_95mm =
                SideEdgePull::begin_with_physical_width(slot(3), (5.0, y).into(), 0, scr, phys_w)
                    .unwrap();
            assert_eq!(
                fast_95mm.update((5.0 + 9.5 * px_per_mm, y).into(), 100),
                SidePullVerdict::RecognizedShort
            );
        }
    }

    #[test]
    fn grip_side_classification_detects_left_right_and_both() {
        let scr = Rectangle::new((0, 0).into(), (1472, 920).into());
        assert_eq!(
            classify_grip_side(scr, &[(120.0, 600.0).into()]),
            Some(crate::osk::GripSide::Left)
        );
        assert_eq!(
            classify_grip_side(scr, &[(1360.0, 600.0).into()]),
            Some(crate::osk::GripSide::Right)
        );
        assert_eq!(
            classify_grip_side(scr, &[(100.0, 600.0).into(), (1380.0, 620.0).into()]),
            Some(crate::osk::GripSide::Both)
        );
        assert_eq!(classify_grip_side(scr, &[(736.0, 500.0).into()]), None);
    }
}

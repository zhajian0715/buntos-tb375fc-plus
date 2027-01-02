// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Touch-optimized Nav-Puck joystick widget for tablet one-handed / split keyboards.
//!
//! Replaces 4 separate arrow keys with a single circular touch puck:
//! - Touch-down reveals subtle directional hints (`↑↓←→`) indicating expected axes.
//! - Cardinal axis snap cone prevents unintended diagonal drift.
//! - Center tap (`r < deadzone_px`) is a no-op to prevent accidental cursor jumps.
//! - Short nudge (`deadzone_px <= r < nudge_threshold_px`) emits 1 precise step on release.
//! - Hold beyond `nudge_threshold_px` enters continuous cruise (`6..=max_hz` Hz).
//! - One-tap mode switch toggles between Cursor (`Output::Key`) and Scroll (`scroll_axis`).

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use gtk4::{self as gtk, gdk, glib, graphene, prelude::*};

use crate::layout::Special;

/// Safe bounds for joystick maximum cruise frequency (Hz).
pub const MIN_JOYSTICK_MAX_HZ: f32 = 8.0;
pub const MAX_JOYSTICK_MAX_HZ: f32 = 26.0;
pub const DEFAULT_JOYSTICK_MAX_HZ: f32 = 18.0;

/// Cardinal direction resolved from a touch displacement vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoystickDirection {
    Up,
    Down,
    Left,
    Right,
}

impl JoystickDirection {
    /// Convert cardinal direction to the corresponding arrow key.
    pub fn to_special(self) -> Special {
        match self {
            Self::Up => Special::Up,
            Self::Down => Special::Down,
            Self::Left => Special::Left,
            Self::Right => Special::Right,
        }
    }

    fn css_class(self) -> &'static str {
        match self {
            Self::Up => "dir-up",
            Self::Down => "dir-down",
            Self::Left => "dir-left",
            Self::Right => "dir-right",
        }
    }
}

/// Active output mode of the Nav-Puck joystick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JoystickMode {
    #[default]
    Cursor,
    Scroll,
}

/// Tunable geometry and repeat-rate parameters for the Nav-Puck.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JoystickConfig {
    pub deadzone_px: f32,
    pub nudge_threshold_px: f32,
    pub max_radius_px: f32,
    pub min_hz: f32,
    pub max_hz: f32,
    /// Cardinal axis dominance ratio to suppress diagonal jitter.
    pub axis_snap_ratio: f32,
}

impl Default for JoystickConfig {
    fn default() -> Self {
        Self {
            deadzone_px: 8.0,
            nudge_threshold_px: 18.0,
            max_radius_px: 34.0,
            min_hz: 6.0,
            max_hz: DEFAULT_JOYSTICK_MAX_HZ,
            axis_snap_ratio: 1.25,
        }
    }
}

impl JoystickConfig {
    pub fn with_max_hz(mut self, max_hz: f32) -> Self {
        self.max_hz = clamp_joystick_max_hz(max_hz);
        self
    }
}

pub fn clamp_joystick_max_hz(hz: f32) -> f32 {
    if hz.is_finite() {
        hz.clamp(MIN_JOYSTICK_MAX_HZ, MAX_JOYSTICK_MAX_HZ)
    } else {
        DEFAULT_JOYSTICK_MAX_HZ
    }
}

/// Classify a displacement vector `(dx, dy)` into a cardinal direction and normalized magnitude
/// `0.0..=1.0`, applying deadzone and cardinal axis snap hysteresis.
pub fn classify_vector(
    dx: f32,
    dy: f32,
    previous: Option<JoystickDirection>,
    cfg: JoystickConfig,
) -> Option<(JoystickDirection, f32)> {
    if !dx.is_finite() || !dy.is_finite() {
        return None;
    }
    let dist = dx.hypot(dy);
    if dist < cfg.deadzone_px {
        return None;
    }
    let ax = dx.abs();
    let ay = dy.abs();
    let dir = if ax > ay * cfg.axis_snap_ratio {
        if dx > 0.0 {
            JoystickDirection::Right
        } else {
            JoystickDirection::Left
        }
    } else if ay > ax * cfg.axis_snap_ratio {
        if dy > 0.0 {
            JoystickDirection::Down
        } else {
            JoystickDirection::Up
        }
    } else if let Some(prev) = previous {
        // Inside the diagonal cone: preserve the previous cardinal axis if its sign still matches
        match prev {
            JoystickDirection::Left if dx < 0.0 => prev,
            JoystickDirection::Right if dx > 0.0 => prev,
            JoystickDirection::Up if dy < 0.0 => prev,
            JoystickDirection::Down if dy > 0.0 => prev,
            _ => dominant_cardinal(dx, dy),
        }
    } else {
        dominant_cardinal(dx, dy)
    };
    let span = (cfg.max_radius_px - cfg.deadzone_px).max(1.0);
    let norm = ((dist - cfg.deadzone_px) / span).clamp(0.0, 1.0);
    Some((dir, norm))
}

fn dominant_cardinal(dx: f32, dy: f32) -> JoystickDirection {
    if dx.abs() >= dy.abs() {
        if dx >= 0.0 {
            JoystickDirection::Right
        } else {
            JoystickDirection::Left
        }
    } else if dy >= 0.0 {
        JoystickDirection::Down
    } else {
        JoystickDirection::Up
    }
}

/// Compute cruise repeat interval (ms) from distance `dist_px >= nudge_threshold_px`.
pub fn cruise_interval_ms(dist_px: f32, cfg: JoystickConfig) -> u64 {
    let max_hz = clamp_joystick_max_hz(cfg.max_hz);
    let min_hz = if cfg.min_hz.is_finite() {
        cfg.min_hz.clamp(1.0, max_hz)
    } else {
        6.0_f32.min(max_hz)
    };
    if !dist_px.is_finite() {
        return (1000.0 / min_hz).round().clamp(30.0, 500.0) as u64;
    }
    let span = (cfg.max_radius_px - cfg.nudge_threshold_px).max(1.0);
    let t = ((dist_px - cfg.nudge_threshold_px) / span).clamp(0.0, 1.0);
    let hz = min_hz + (max_hz - min_hz) * t;
    (1000.0 / hz).round().clamp(30.0, 500.0) as u64
}

/// Map direction and normalized magnitude (`0.0..=1.0`) to Wayland discrete-120 scroll delta.
pub fn scroll_v120(dir: JoystickDirection, magnitude: f32) -> (i32, i32) {
    let mag = if magnitude.is_finite() {
        magnitude.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let step = (48.0 + 132.0 * mag).round() as i32;
    match dir {
        JoystickDirection::Up => (0, -step),
        JoystickDirection::Down => (0, step),
        JoystickDirection::Left => (-step, 0),
        JoystickDirection::Right => (step, 0),
    }
}

/// Pure state machine for the Nav-Puck touch lifecycle.
#[derive(Clone, Debug, Default)]
pub struct JoystickState {
    pub active: bool,
    pub origin: (f32, f32),
    pub current_dir: Option<JoystickDirection>,
    pub current_dist: f32,
    pub current_norm: f32,
    pub cruising: bool,
}

/// Action returned by the state machine on touch updates/releases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoystickEvent {
    None,
    /// Direction hint changed while inside nudge zone.
    Hint(Option<JoystickDirection>),
    /// Entered or updated cruise with an immediate first step and repeat interval (ms).
    StartCruise {
        dir: JoystickDirection,
        interval_ms: u64,
    },
    /// Released inside nudge zone: emit 1 precise step.
    Nudge(JoystickDirection),
    /// Released after cruise or center-tap no-op: stop cruise timer.
    Stop,
}

impl JoystickState {
    pub fn begin(&mut self, x: f32, y: f32) {
        self.active = true;
        self.origin = (x, y);
        self.current_dir = None;
        self.current_dist = 0.0;
        self.current_norm = 0.0;
        self.cruising = false;
    }

    pub fn update(&mut self, x: f32, y: f32, cfg: JoystickConfig) -> JoystickEvent {
        if !self.active || !x.is_finite() || !y.is_finite() {
            return JoystickEvent::None;
        }
        let dx = x - self.origin.0;
        let dy = y - self.origin.1;
        let dist = dx.hypot(dy);
        self.current_dist = dist;

        let classified = classify_vector(dx, dy, self.current_dir, cfg);
        let prev_dir = self.current_dir;
        match classified {
            None => {
                self.current_dir = None;
                self.current_norm = 0.0;
                if self.cruising {
                    self.cruising = false;
                    return JoystickEvent::Stop;
                }
                if prev_dir.is_some() {
                    return JoystickEvent::Hint(None);
                }
                JoystickEvent::None
            }
            Some((dir, norm)) => {
                self.current_dir = Some(dir);
                self.current_norm = norm;
                if dist >= cfg.nudge_threshold_px {
                    let interval_ms = cruise_interval_ms(dist, cfg);
                    if !self.cruising || prev_dir != Some(dir) {
                        self.cruising = true;
                        return JoystickEvent::StartCruise { dir, interval_ms };
                    }
                    JoystickEvent::None
                } else {
                    if self.cruising {
                        self.cruising = false;
                        return JoystickEvent::Stop;
                    }
                    if prev_dir != Some(dir) {
                        return JoystickEvent::Hint(Some(dir));
                    }
                    JoystickEvent::None
                }
            }
        }
    }

    pub fn end(&mut self) -> JoystickEvent {
        if !self.active {
            return JoystickEvent::None;
        }
        let was_cruising = self.cruising;
        let dir = self.current_dir;
        self.reset();
        if was_cruising {
            JoystickEvent::Stop
        } else if let Some(dir) = dir {
            // Short nudge inside [deadzone, nudge_threshold) -> 1 precise step
            JoystickEvent::Nudge(dir)
        } else {
            // Center tap inside deadzone -> anti-accidental no-op
            JoystickEvent::Stop
        }
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.current_dir = None;
        self.current_dist = 0.0;
        self.current_norm = 0.0;
        self.cruising = false;
    }
}

struct NavPuckInner {
    container: gtk::Box,
    puck: gtk::Overlay,
    nub: gtk::Label,
    mode_btn: gtk::Button,
    config: Cell<JoystickConfig>,
    mode: Cell<JoystickMode>,
    scroll_supported: Cell<bool>,
    state: RefCell<JoystickState>,
    sequence: RefCell<Option<gdk::EventSequence>>,
    cruise_timer: RefCell<Option<glib::SourceId>>,
    on_step: RefCell<Option<Rc<dyn Fn(JoystickDirection)>>>,
    on_scroll: RefCell<Option<Rc<dyn Fn(i32, i32)>>>,
}

/// Interactive GTK4 touch Nav-Puck widget + adjacent Cursor/Scroll mode toggle.
#[derive(Clone)]
pub struct NavPuck(Rc<NavPuckInner>);

impl NavPuck {
    pub fn new() -> Self {
        let container = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .valign(gtk::Align::Center)
            .css_classes(["osk-nav-cluster"])
            .build();

        let mode_btn = gtk::Button::builder()
            .label("✥")
            .css_classes(["osk-tool-btn", "osk-nav-mode-btn"])
            .focusable(false)
            .tooltip_text("切换摇杆模式：光标 / 滚动")
            .build();
        mode_btn.update_property(&[gtk::accessible::Property::Label("摇杆模式切换")]);

        let puck = gtk::Overlay::builder()
            .css_classes(["osk-nav-puck"])
            .focusable(false)
            .build();
        puck.set_size_request(40, 40);
        puck.update_property(&[gtk::accessible::Property::Label("触屏方向摇杆")]);

        let base = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        base.set_size_request(40, 40);
        puck.set_child(Some(&base));

        // Directional light-hint overlay (subtle ↑↓←→ visible on touch-down)
        let hints = gtk::Grid::builder()
            .column_homogeneous(true)
            .row_homogeneous(true)
            .can_target(false)
            .css_classes(["osk-nav-hints"])
            .build();
        let mk_hint = |glyph: &str, cls: &str| {
            gtk::Label::builder()
                .label(glyph)
                .css_classes(["osk-nav-hint", cls])
                .can_target(false)
                .accessible_role(gtk::AccessibleRole::Presentation)
                .build()
        };
        hints.attach(&mk_hint("↑", "hint-up"), 1, 0, 1, 1);
        hints.attach(&mk_hint("←", "hint-left"), 0, 1, 1, 1);
        hints.attach(&mk_hint("→", "hint-right"), 2, 1, 1, 1);
        hints.attach(&mk_hint("↓", "hint-down"), 1, 2, 1, 1);
        puck.add_overlay(&hints);
        puck.set_measure_overlay(&hints, false);

        let nub = gtk::Label::builder()
            .label("●")
            .css_classes(["osk-nav-nub"])
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .can_target(false)
            .accessible_role(gtk::AccessibleRole::Presentation)
            .build();
        puck.add_overlay(&nub);
        puck.set_measure_overlay(&nub, false);

        container.append(&mode_btn);
        container.append(&puck);

        let nav = Self(Rc::new(NavPuckInner {
            container,
            puck,
            nub,
            mode_btn,
            config: Cell::new(JoystickConfig::default()),
            mode: Cell::new(JoystickMode::Cursor),
            scroll_supported: Cell::new(true),
            state: RefCell::new(JoystickState::default()),
            sequence: RefCell::new(None),
            cruise_timer: RefCell::new(None),
            on_step: RefCell::new(None),
            on_scroll: RefCell::new(None),
        }));
        nav.wire_events();
        nav
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.0.container
    }

    pub fn set_max_hz(&self, max_hz: f32) {
        let cfg = self.0.config.get().with_max_hz(max_hz);
        self.0.config.set(cfg);
    }

    pub fn set_scroll_supported(&self, supported: bool) {
        self.0.scroll_supported.set(supported);
        self.0.mode_btn.set_visible(supported);
        self.0.mode_btn.set_sensitive(supported);
        if !supported && self.0.mode.get() == JoystickMode::Scroll {
            self.set_mode(JoystickMode::Cursor);
        }
    }

    pub fn set_mode(&self, mode: JoystickMode) {
        let mode = if !self.0.scroll_supported.get() && mode == JoystickMode::Scroll {
            JoystickMode::Cursor
        } else {
            mode
        };
        self.0.mode.set(mode);
        match mode {
            JoystickMode::Cursor => {
                self.0.mode_btn.set_label("✥");
                self.0.mode_btn.remove_css_class("active");
                self.0.puck.remove_css_class("scroll-mode");
            }
            JoystickMode::Scroll => {
                self.0.mode_btn.set_label("⇅");
                self.0.mode_btn.add_css_class("active");
                self.0.puck.add_css_class("scroll-mode");
            }
        }
    }

    pub fn mode(&self) -> JoystickMode {
        self.0.mode.get()
    }

    pub fn connect_step(&self, f: impl Fn(JoystickDirection) + 'static) {
        self.0.on_step.replace(Some(Rc::new(f)));
    }

    pub fn connect_scroll(&self, f: impl Fn(i32, i32) + 'static) {
        self.0.on_scroll.replace(Some(Rc::new(f)));
    }

    pub fn reset(&self) {
        self.0.stop_cruise();
        self.0.state.borrow_mut().reset();
        self.0.sequence.replace(None);
        self.0.clear_visuals();
    }

    fn wire_events(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.mode_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let next = match inner.mode.get() {
                    JoystickMode::Cursor => JoystickMode::Scroll,
                    JoystickMode::Scroll => JoystickMode::Cursor,
                };
                NavPuck(inner).set_mode(next);
            }
        });

        let ctrl = gtk::EventControllerLegacy::new();
        let weak = Rc::downgrade(&self.0);
        ctrl.connect_event(move |_, event| match weak.upgrade() {
            Some(inner) => inner.on_event(event),
            None => glib::Propagation::Proceed,
        });
        self.0.puck.add_controller(ctrl);
    }
}

impl Default for NavPuck {
    fn default() -> Self {
        Self::new()
    }
}

impl NavPuckInner {
    fn on_event(self: &Rc<Self>, event: &gdk::Event) -> glib::Propagation {
        use gdk::EventType;
        let kind = event.event_type();
        let (seq, phase) = match kind {
            EventType::TouchBegin => (Some(event.event_sequence()), 0),
            EventType::TouchUpdate => (Some(event.event_sequence()), 1),
            EventType::TouchEnd => (Some(event.event_sequence()), 2),
            EventType::TouchCancel => (Some(event.event_sequence()), 3),
            EventType::ButtonPress => {
                let primary = event
                    .downcast_ref::<gdk::ButtonEvent>()
                    .is_some_and(|b| b.button() == gdk::BUTTON_PRIMARY);
                if !primary || event.is_pointer_emulated() {
                    return glib::Propagation::Proceed;
                }
                (None, 0)
            }
            EventType::MotionNotify => {
                if !self.state.borrow().active
                    || self.sequence.borrow().is_some()
                    || event.is_pointer_emulated()
                {
                    return glib::Propagation::Proceed;
                }
                (None, 1)
            }
            EventType::ButtonRelease => {
                let primary = event
                    .downcast_ref::<gdk::ButtonEvent>()
                    .is_some_and(|b| b.button() == gdk::BUTTON_PRIMARY);
                if !primary || event.is_pointer_emulated() {
                    return glib::Propagation::Proceed;
                }
                (None, 2)
            }
            EventType::GrabBroken => {
                self.cancel();
                return glib::Propagation::Proceed;
            }
            _ => return glib::Propagation::Proceed,
        };

        let pt = self.local_point(event);
        match phase {
            0 => {
                // Guard against multi-touch hijack while a first finger is already active
                if self.state.borrow().active {
                    return glib::Propagation::Proceed;
                }
                let Some(pt) = pt else {
                    return glib::Propagation::Proceed;
                };
                self.stop_cruise();
                self.sequence.replace(seq);
                self.state.borrow_mut().begin(pt.x(), pt.y());
                self.puck.add_css_class("active");
                self.set_direction_class(None);
                glib::Propagation::Stop
            }
            1 => {
                if *self.sequence.borrow() != seq {
                    return glib::Propagation::Proceed;
                }
                let Some(pt) = pt else {
                    return glib::Propagation::Stop;
                };
                let cfg = self.config.get();
                let ev = self.state.borrow_mut().update(pt.x(), pt.y(), cfg);
                self.update_nub_offset(pt.x(), pt.y(), cfg);
                match ev {
                    JoystickEvent::None => {}
                    JoystickEvent::Hint(dir) => self.set_direction_class(dir),
                    JoystickEvent::StartCruise { dir, interval_ms } => {
                        self.set_direction_class(Some(dir));
                        self.emit(dir, self.state.borrow().current_norm);
                        self.start_cruise(interval_ms);
                    }
                    JoystickEvent::Stop => {
                        self.stop_cruise();
                        self.set_direction_class(self.state.borrow().current_dir);
                    }
                    JoystickEvent::Nudge(_) => {}
                }
                glib::Propagation::Stop
            }
            2 => {
                if *self.sequence.borrow() != seq {
                    return glib::Propagation::Proceed;
                }
                let ev = self.state.borrow_mut().end();
                self.stop_cruise();
                self.sequence.replace(None);
                self.clear_visuals();
                if let JoystickEvent::Nudge(dir) = ev {
                    self.emit(dir, 0.35);
                }
                glib::Propagation::Stop
            }
            _ => {
                if *self.sequence.borrow() == seq {
                    self.cancel();
                }
                glib::Propagation::Stop
            }
        }
    }

    fn local_point(&self, event: &gdk::Event) -> Option<graphene::Point> {
        let (x, y) = event.position()?;
        let native = self.puck.native()?;
        let (dx, dy) = native.surface_transform();
        native.upcast_ref::<gtk::Widget>().compute_point(
            &self.puck,
            &graphene::Point::new((x - dx) as f32, (y - dy) as f32),
        )
    }

    fn update_nub_offset(&self, x: f32, y: f32, cfg: JoystickConfig) {
        let (ox, oy) = self.state.borrow().origin;
        let dx = (x - ox).clamp(-cfg.max_radius_px, cfg.max_radius_px);
        let dy = (y - oy).clamp(-cfg.max_radius_px, cfg.max_radius_px);
        let max_shift = 10.0_f32;
        let sx = ((dx / cfg.max_radius_px.max(1.0)) * max_shift).round() as i32;
        let sy = ((dy / cfg.max_radius_px.max(1.0)) * max_shift).round() as i32;
        self.nub.set_margin_start(sx.max(0));
        self.nub.set_margin_end((-sx).max(0));
        self.nub.set_margin_top(sy.max(0));
        self.nub.set_margin_bottom((-sy).max(0));
    }

    fn emit(&self, dir: JoystickDirection, magnitude: f32) {
        match self.mode.get() {
            JoystickMode::Cursor => {
                let cb = self.on_step.borrow().clone();
                if let Some(cb) = cb {
                    cb(dir);
                }
            }
            JoystickMode::Scroll => {
                let (dx, dy) = scroll_v120(dir, magnitude);
                let cb = self.on_scroll.borrow().clone();
                if let Some(cb) = cb {
                    cb(dx, dy);
                }
            }
        }
    }

    fn start_cruise(self: &Rc<Self>, interval_ms: u64) {
        self.stop_cruise();
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(Duration::from_millis(interval_ms), move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.cruise_timer.borrow_mut().take();
            let (cruising, dir, norm, dist) = {
                let st = inner.state.borrow();
                (st.cruising, st.current_dir, st.current_norm, st.current_dist)
            };
            if !cruising {
                return;
            }
            if let Some(dir) = dir {
                inner.emit(dir, norm);
            }
            // Dynamically recompute repeat interval from live finger displacement
            let next_ms = cruise_interval_ms(dist, inner.config.get());
            inner.start_cruise(next_ms);
        });
        self.cruise_timer.replace(Some(timer));
    }

    fn stop_cruise(&self) {
        if let Some(src) = self.cruise_timer.borrow_mut().take() {
            src.remove();
        }
    }

    fn cancel(&self) {
        self.stop_cruise();
        self.state.borrow_mut().reset();
        self.sequence.replace(None);
        self.clear_visuals();
    }

    fn set_direction_class(&self, dir: Option<JoystickDirection>) {
        for cls in ["dir-up", "dir-down", "dir-left", "dir-right"] {
            self.puck.remove_css_class(cls);
        }
        if let Some(dir) = dir {
            self.puck.add_css_class(dir.css_class());
        }
    }

    fn clear_visuals(&self) {
        self.puck.remove_css_class("active");
        self.set_direction_class(None);
        self.nub.set_margin_start(0);
        self.nub.set_margin_end(0);
        self.nub.set_margin_top(0);
        self.nub.set_margin_bottom(0);
    }
}

impl Drop for NavPuckInner {
    fn drop(&mut self) {
        self.stop_cruise();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn center_tap_inside_deadzone_is_noop() {
        let cfg = JoystickConfig::default();
        let mut st = JoystickState::default();
        st.begin(22.0, 22.0);
        assert_eq!(st.update(25.0, 24.0, cfg), JoystickEvent::None);
        // Release inside deadzone -> Stop (no Nudge emitted)
        assert_eq!(st.end(), JoystickEvent::Stop);
    }

    #[test]
    fn short_nudge_emits_single_step_on_release() {
        let cfg = JoystickConfig::default();
        let mut st = JoystickState::default();
        st.begin(22.0, 22.0);
        // Move 12px right (between deadzone 8px and nudge threshold 18px)
        assert_eq!(
            st.update(34.0, 23.0, cfg),
            JoystickEvent::Hint(Some(JoystickDirection::Right))
        );
        assert_eq!(st.end(), JoystickEvent::Nudge(JoystickDirection::Right));
    }

    #[test]
    fn hold_beyond_nudge_enters_cruise_and_release_does_not_double_step() {
        let cfg = JoystickConfig::default();
        let mut st = JoystickState::default();
        st.begin(22.0, 22.0);
        match st.update(22.0, 2.0, cfg) {
            JoystickEvent::StartCruise { dir, interval_ms } => {
                assert_eq!(dir, JoystickDirection::Up);
                assert!(interval_ms >= 35 && interval_ms <= 200);
            }
            other => panic!("expected StartCruise, got {other:?}"),
        }
        // Release after cruising stops timer without emitting an extra Nudge
        assert_eq!(st.end(), JoystickEvent::Stop);
    }

    #[test]
    fn cardinal_axis_snap_prevents_diagonal_jitter() {
        let cfg = JoystickConfig::default();
        // Established Right, slight diagonal wobble (dx=15, dy=13) stays Right
        let (dir, _) = classify_vector(15.0, 13.0, Some(JoystickDirection::Right), cfg).unwrap();
        assert_eq!(dir, JoystickDirection::Right);
        // Clear vertical push (dx=5, dy=20) switches to Down
        let (dir, _) = classify_vector(5.0, 20.0, Some(JoystickDirection::Right), cfg).unwrap();
        assert_eq!(dir, JoystickDirection::Down);
        // Non-finite inputs safely return None
        assert_eq!(classify_vector(f32::NAN, 10.0, None, cfg), None);
    }

    #[test]
    fn cruise_rate_scales_monotonically_within_bounds() {
        let cfg = JoystickConfig::default().with_max_hz(24.0);
        let slow = cruise_interval_ms(cfg.nudge_threshold_px, cfg);
        let fast = cruise_interval_ms(cfg.max_radius_px, cfg);
        assert!(slow > fast);
        assert_eq!(clamp_joystick_max_hz(2.0), MIN_JOYSTICK_MAX_HZ);
        assert_eq!(clamp_joystick_max_hz(99.0), MAX_JOYSTICK_MAX_HZ);
        assert_eq!(clamp_joystick_max_hz(f32::NAN), DEFAULT_JOYSTICK_MAX_HZ);
    }

    #[test]
    fn scroll_v120_maps_cardinal_directions_cleanly() {
        assert_eq!(scroll_v120(JoystickDirection::Up, 0.0), (0, -48));
        assert_eq!(scroll_v120(JoystickDirection::Down, 1.0), (0, 180));
        assert_eq!(scroll_v120(JoystickDirection::Left, 0.5), (-114, 0));
        assert_eq!(scroll_v120(JoystickDirection::Right, 0.5), (114, 0));
    }
}

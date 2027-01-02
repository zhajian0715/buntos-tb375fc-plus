// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Touch-optimized Cairo/GSK 120Hz Nav-Puck joystick widget for tablet one-handed / split keyboards.
//!
//! Replaces 4 separate arrow keys with a single circular vector touch puck:
//! - Crisp Cairo vector glass ring, 4 cardinal chevron hints, and analog nub with 120Hz spring-back.
//! - Cardinal axis snap cone prevents unintended diagonal drift.
//! - Center tap (`r < deadzone_px`) is a no-op to prevent accidental cursor jumps.
//! - Short nudge (`deadzone_px <= r < nudge_threshold_px`) emits 1 precise step on release.
//! - Crossing `nudge_threshold_px` emits step 1 immediately, starts a 90 ms dwell timer, and ramps
//!   repeat frequency quadratically (`t^2`) up to `max_hz`.
//! - Retreating into the nudge band after already emitting in the same touch sequence never
//!   double-steps on release (`emitted_in_sequence`).

use std::{
    cell::{Cell, RefCell},
    f64::consts::TAU,
    rc::Rc,
    time::Duration,
};

use gtk4::{self as gtk, cairo, gdk, glib, graphene, prelude::*};

use crate::layout::Special;

/// Safe bounds for joystick maximum cruise frequency (Hz).
pub const MIN_JOYSTICK_MAX_HZ: f32 = 8.0;
pub const MAX_JOYSTICK_MAX_HZ: f32 = 26.0;
pub const DEFAULT_JOYSTICK_MAX_HZ: f32 = 18.0;
/// Dwell delay (ms) after crossing `nudge_threshold_px` before continuous repeat kicks in.
pub const CRUISE_DWELL_MS: u64 = 90;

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
    pub axis_snap_ratio: f32,
}

impl Default for JoystickConfig {
    fn default() -> Self {
        Self {
            deadzone_px: 8.0,
            nudge_threshold_px: 18.0,
            max_radius_px: 44.0,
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

/// Compute cruise repeat interval (ms) from distance `dist_px >= nudge_threshold_px`
/// using a quadratic (`t^2`) ramp for fine control near the threshold and smooth acceleration at the rim.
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
    let hz = min_hz + (max_hz - min_hz) * t * t;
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
    /// True once at least one cruise step has been emitted in the current touch sequence.
    /// Prevents double-stepping if the finger retreats into the nudge band before release.
    pub emitted_in_sequence: bool,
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
    /// Released inside nudge zone without prior cruise emission: emit 1 precise step.
    Nudge(JoystickDirection),
    /// Released after cruise/emission or center-tap no-op: stop cruise timer.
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
        self.emitted_in_sequence = false;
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
                        self.emitted_in_sequence = true;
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
        let suppress_nudge = self.cruising || self.emitted_in_sequence;
        let dir = self.current_dir;
        self.reset();
        if suppress_nudge {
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
        self.emitted_in_sequence = false;
    }
}

struct NavPuckInner {
    container: gtk::Box,
    canvas: gtk::DrawingArea,
    mode_btn: gtk::Button,
    config: Cell<JoystickConfig>,
    mode: Cell<JoystickMode>,
    scroll_supported: Cell<bool>,
    state: RefCell<JoystickState>,
    sequence: RefCell<Option<gdk::EventSequence>>,
    cruise_timer: RefCell<Option<glib::SourceId>>,
    /// Normalized nub offset `(-1.0..=1.0, -1.0..=1.0)` for Cairo drawing & spring-back.
    nub_pos: Cell<(f32, f32)>,
    nub_vel: Cell<(f32, f32)>,
    active_dir: Cell<Option<JoystickDirection>>,
    is_pressed: Cell<bool>,
    spring_tick: RefCell<Option<gtk::TickCallbackId>>,
    last_tick_us: Cell<Option<i64>>,
    on_step: RefCell<Option<Rc<dyn Fn(JoystickDirection)>>>,
    on_scroll: RefCell<Option<Rc<dyn Fn(i32, i32)>>>,
    on_mode_changed: RefCell<Option<Rc<dyn Fn(JoystickMode)>>>,
}

/// Interactive GTK4 Cairo/GSK 120Hz touch Nav-Puck widget + adjacent Cursor/Scroll mode toggle.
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

        let canvas = gtk::DrawingArea::builder()
            .css_classes(["osk-nav-puck"])
            .focusable(false)
            .build();
        canvas.set_size_request(44, 44);
        canvas.update_property(&[gtk::accessible::Property::Label("触屏方向摇杆")]);

        container.append(&mode_btn);
        container.append(&canvas);

        let nav = Self(Rc::new(NavPuckInner {
            container,
            canvas,
            mode_btn,
            config: Cell::new(JoystickConfig::default()),
            mode: Cell::new(JoystickMode::Cursor),
            scroll_supported: Cell::new(true),
            state: RefCell::new(JoystickState::default()),
            sequence: RefCell::new(None),
            cruise_timer: RefCell::new(None),
            nub_pos: Cell::new((0.0, 0.0)),
            nub_vel: Cell::new((0.0, 0.0)),
            active_dir: Cell::new(None),
            is_pressed: Cell::new(false),
            spring_tick: RefCell::new(None),
            last_tick_us: Cell::new(None),
            on_step: RefCell::new(None),
            on_scroll: RefCell::new(None),
            on_mode_changed: RefCell::new(None),
        }));
        nav.wire_draw();
        nav.wire_events();
        nav
    }

    /// Full cluster (`mode_btn` + `canvas`) used in Docked / Split `NavStrip`.
    pub fn widget(&self) -> &gtk::Box {
        &self.0.container
    }

    /// Standalone vector puck `DrawingArea` for Row-4 integration in Floating compact mode.
    pub fn canvas(&self) -> &gtk::DrawingArea {
        &self.0.canvas
    }

    /// Detach `canvas` from its current parent (`gtk::Box` or `gtk::Grid`) without destroying it.
    /// Always cancels any active touch/cruise first so GTK cannot drop the release event on reparent.
    pub fn detach_canvas(&self) {
        self.0.cancel();
        if let Some(parent) = self.0.canvas.parent() {
            if let Ok(grid) = parent.clone().downcast::<gtk::Grid>() {
                grid.remove(&self.0.canvas);
            } else if let Ok(bx) = parent.downcast::<gtk::Box>() {
                bx.remove(&self.0.canvas);
            }
        }
    }

    /// Restore `canvas` back into the `NavStrip` cluster (`44×44`).
    pub fn restore_to_cluster(&self) {
        if self
            .0
            .canvas
            .parent()
            .is_some_and(|p| p == self.0.container.clone().upcast::<gtk::Widget>())
        {
            return;
        }
        self.detach_canvas();
        self.0.canvas.remove_css_class("integrated");
        self.0.canvas.set_size_request(44, 44);
        self.0.canvas.set_hexpand(false);
        self.0.canvas.set_vexpand(false);
        self.0.canvas.set_margin_start(0);
        self.0.canvas.set_margin_end(0);
        self.0.canvas.set_margin_top(0);
        self.0.canvas.set_margin_bottom(0);
        self.0.container.append(&self.0.canvas);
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

    pub fn scroll_supported(&self) -> bool {
        self.0.scroll_supported.get()
    }

    pub fn toggle_mode(&self) {
        let next = match self.0.mode.get() {
            JoystickMode::Cursor if self.0.scroll_supported.get() => JoystickMode::Scroll,
            _ => JoystickMode::Cursor,
        };
        self.set_mode(next);
    }

    pub fn set_mode(&self, mode: JoystickMode) {
        let mode = if !self.0.scroll_supported.get() && mode == JoystickMode::Scroll {
            JoystickMode::Cursor
        } else {
            mode
        };
        if self.0.mode.get() != mode {
            // Stop any active cruise so a single held gesture never mutates mode mid-flight.
            self.0.cancel();
        }
        self.0.mode.set(mode);
        match mode {
            JoystickMode::Cursor => {
                self.0.mode_btn.set_label("✥");
                self.0.mode_btn.remove_css_class("active");
                self.0.canvas.remove_css_class("scroll-mode");
            }
            JoystickMode::Scroll => {
                self.0.mode_btn.set_label("⇅");
                self.0.mode_btn.add_css_class("active");
                self.0.canvas.add_css_class("scroll-mode");
            }
        }
        self.0.canvas.queue_draw();
        let cb = self.0.on_mode_changed.borrow().clone();
        if let Some(cb) = cb {
            cb(mode);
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

    pub fn connect_mode_changed(&self, f: impl Fn(JoystickMode) + 'static) {
        self.0.on_mode_changed.replace(Some(Rc::new(f)));
    }

    pub fn reset(&self) {
        self.0.cancel();
    }

    fn wire_draw(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.canvas.set_draw_func(move |_area, cr, width, height| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            draw_nav_puck(
                cr,
                f64::from(width),
                f64::from(height),
                inner.nub_pos.get(),
                inner.is_pressed.get(),
                inner.active_dir.get(),
                inner.mode.get(),
            );
        });
    }

    fn wire_events(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.mode_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                NavPuck(inner).toggle_mode();
            }
        });

        let controller = gtk::EventControllerLegacy::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&self.0);
        controller.connect_event(move |_, event| {
            let Some(inner) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            inner.handle_event(event)
        });
        self.0.canvas.add_controller(controller);

        let weak_unmap = Rc::downgrade(&self.0);
        self.0.canvas.connect_unmap(move |_| {
            if let Some(inner) = weak_unmap.upgrade() {
                inner.cancel();
            }
        });
    }
}

impl Default for NavPuck {
    fn default() -> Self {
        Self::new()
    }
}

fn draw_nav_puck(
    cr: &cairo::Context,
    w: f64,
    h: f64,
    nub: (f32, f32),
    pressed: bool,
    dir: Option<JoystickDirection>,
    mode: JoystickMode,
) {
    if w <= 2.0 || h <= 2.0 {
        return;
    }
    let cx = w * 0.5;
    let cy = h * 0.5;
    // Strictly bound outer radius to canvas size minus rim stroke allowance so 20px-tall
    // calibrated rows (row_height = 24px) never clip the pressed 1.6px rim.
    let stroke_pad = if pressed { 1.8 } else { 1.4 };
    let r = (w.min(h) * 0.5 - stroke_pad).max(4.0);
    let scroll = mode == JoystickMode::Scroll;

    // Outer glass well
    cr.arc(cx, cy, r, 0.0, TAU);
    if scroll {
        cr.set_source_rgba(0.24, 0.52, 0.96, if pressed { 0.30 } else { 0.20 });
    } else {
        cr.set_source_rgba(1.0, 1.0, 1.0, if pressed { 0.14 } else { 0.08 });
    }
    let _ = cr.fill_preserve();

    // Rim stroke
    if pressed {
        cr.set_source_rgba(0.32, 0.62, 1.0, 0.92);
        cr.set_line_width(1.6);
    } else if scroll {
        cr.set_source_rgba(0.32, 0.62, 1.0, 0.55);
        cr.set_line_width(1.2);
    } else {
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.22);
        cr.set_line_width(1.0);
    }
    let _ = cr.stroke();

    // 4 cardinal chevron hints
    let chevron_dist = r * 0.68;
    let chevron_sz = (r * 0.16).clamp(1.4, 4.0);
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    for (d, dx, dy) in [
        (JoystickDirection::Up, 0.0_f64, -1.0_f64),
        (JoystickDirection::Down, 0.0, 1.0),
        (JoystickDirection::Left, -1.0, 0.0),
        (JoystickDirection::Right, 1.0, 0.0),
    ] {
        let active = dir == Some(d);
        if active {
            cr.set_source_rgba(0.36, 0.68, 1.0, 1.0);
            cr.set_line_width(1.9);
        } else if pressed {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.62);
            cr.set_line_width(1.3);
        } else {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.28);
            cr.set_line_width(1.1);
        }
        let px = cx + dx * chevron_dist;
        let py = cy + dy * chevron_dist;
        // Perpendicular vector
        let tx = -dy;
        let ty = dx;
        cr.move_to(
            px - dx * chevron_sz * 0.65 + tx * chevron_sz,
            py - dy * chevron_sz * 0.65 + ty * chevron_sz,
        );
        cr.line_to(px + dx * chevron_sz * 0.45, py + dy * chevron_sz * 0.45);
        cr.line_to(
            px - dx * chevron_sz * 0.65 - tx * chevron_sz,
            py - dy * chevron_sz * 0.65 - ty * chevron_sz,
        );
        let _ = cr.stroke();
    }

    // Analog nub
    let travel = r * 0.42;
    let nx = cx + f64::from(nub.0.clamp(-1.0, 1.0)) * travel;
    let ny = cy + f64::from(nub.1.clamp(-1.0, 1.0)) * travel;
    let nub_r = (r * 0.30).clamp(5.0, 10.5);

    // Subtle drop shadow
    cr.arc(nx, ny + 1.2, nub_r, 0.0, TAU);
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.26);
    let _ = cr.fill();

    // Main nub disc
    cr.arc(nx, ny, nub_r, 0.0, TAU);
    if pressed || scroll {
        cr.set_source_rgba(0.30, 0.60, 1.0, 0.96);
    } else {
        cr.set_source_rgba(0.86, 0.90, 0.96, 0.88);
    }
    let _ = cr.fill();

    // Specular highlight dot
    cr.arc(nx - nub_r * 0.24, ny - nub_r * 0.24, nub_r * 0.32, 0.0, TAU);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.40);
    let _ = cr.fill();
}

impl NavPuckInner {
    fn handle_event(self: &Rc<Self>, event: &gdk::Event) -> glib::Propagation {
        use gdk::EventType;
        let (seq, phase) = match event.event_type() {
            EventType::TouchBegin => (Some(event.event_sequence()), 0u8),
            EventType::TouchUpdate => (Some(event.event_sequence()), 1u8),
            EventType::TouchEnd => (Some(event.event_sequence()), 2u8),
            EventType::TouchCancel => (Some(event.event_sequence()), 3u8),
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
                self.stop_spring();
                self.sequence.replace(seq);
                self.state.borrow_mut().begin(pt.x(), pt.y());
                self.is_pressed.set(true);
                self.active_dir.set(None);
                self.nub_pos.set((0.0, 0.0));
                self.nub_vel.set((0.0, 0.0));
                self.canvas.add_css_class("active");
                self.canvas.queue_draw();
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
                    JoystickEvent::Hint(dir) => self.active_dir.set(dir),
                    JoystickEvent::StartCruise { dir, .. } => {
                        self.active_dir.set(Some(dir));
                        self.emit(dir, self.state.borrow().current_norm);
                        // 90 ms continuous dwell timer before quadratic repeat ramp kicks in
                        self.start_cruise(CRUISE_DWELL_MS);
                    }
                    JoystickEvent::Stop => {
                        self.stop_cruise();
                        self.active_dir.set(self.state.borrow().current_dir);
                    }
                    JoystickEvent::Nudge(_) => {}
                }
                self.canvas.queue_draw();
                glib::Propagation::Stop
            }
            2 => {
                if *self.sequence.borrow() != seq {
                    return glib::Propagation::Proceed;
                }
                let ev = self.state.borrow_mut().end();
                self.stop_cruise();
                self.sequence.replace(None);
                self.is_pressed.set(false);
                self.active_dir.set(None);
                self.canvas.remove_css_class("active");
                self.start_spring_back();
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
        let native = self.canvas.native()?;
        let (dx, dy) = native.surface_transform();
        native.upcast_ref::<gtk::Widget>().compute_point(
            &self.canvas,
            &graphene::Point::new((x - dx) as f32, (y - dy) as f32),
        )
    }

    fn update_nub_offset(&self, x: f32, y: f32, cfg: JoystickConfig) {
        let (ox, oy) = self.state.borrow().origin;
        let dx = x - ox;
        let dy = y - oy;
        let dist = dx.hypot(dy);
        let max_r = cfg.max_radius_px.max(1.0);
        let (nx, ny) = if dist > max_r {
            (dx / dist, dy / dist)
        } else {
            (dx / max_r, dy / max_r)
        };
        self.nub_pos.set((nx.clamp(-1.0, 1.0), ny.clamp(-1.0, 1.0)));
    }

    fn start_spring_back(self: &Rc<Self>) {
        self.stop_spring();
        let (px, py) = self.nub_pos.get();
        if px.hypot(py) < 0.005 {
            self.nub_pos.set((0.0, 0.0));
            self.nub_vel.set((0.0, 0.0));
            self.canvas.queue_draw();
            return;
        }
        self.last_tick_us.set(None);
        let weak = Rc::downgrade(self);
        let id = self.canvas.add_tick_callback(move |widget, clock| {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let now_us = clock.frame_time();
            let dt = match inner.last_tick_us.replace(Some(now_us)) {
                Some(prev) => ((now_us - prev) as f32 / 1_000_000.0).clamp(0.001, 0.25),
                None => 1.0 / 120.0,
            };
            // Exact closed-form critically damped oscillator (omega = 28 rad/s): unconditionally
            // stable and non-oscillatory even under severe frame drops (30 Hz / 50+ ms).
            let omega = 28.0_f32;
            let (x0, y0) = inner.nub_pos.get();
            let (vx0, vy0) = inner.nub_vel.get();
            let (x, vx) = step_critically_damped(x0, vx0, omega, dt);
            let (y, vy) = step_critically_damped(y0, vy0, omega, dt);
            if x.hypot(y) < 0.005 && vx.hypot(vy) < 0.01 {
                inner.nub_pos.set((0.0, 0.0));
                inner.nub_vel.set((0.0, 0.0));
                inner.spring_tick.borrow_mut().take();
                widget.queue_draw();
                return glib::ControlFlow::Break;
            }
            inner.nub_pos.set((x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0)));
            inner.nub_vel.set((vx, vy));
            widget.queue_draw();
            glib::ControlFlow::Continue
        });
        self.spring_tick.replace(Some(id));
    }

    fn stop_spring(&self) {
        if let Some(id) = self.spring_tick.borrow_mut().take() {
            id.remove();
        }
        self.last_tick_us.set(None);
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
            // Dynamically recompute repeat interval from live finger displacement (quadratic t^2)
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
        self.stop_spring();
        self.state.borrow_mut().reset();
        self.sequence.replace(None);
        self.is_pressed.set(false);
        self.active_dir.set(None);
        self.nub_pos.set((0.0, 0.0));
        self.nub_vel.set((0.0, 0.0));
        self.canvas.remove_css_class("active");
        self.canvas.queue_draw();
    }
}

impl Drop for NavPuckInner {
    fn drop(&mut self) {
        self.stop_cruise();
        self.stop_spring();
    }
}

/// Exact closed-form critically damped spring step towards 0:
/// `x(t) = e^(-w t) * (x0 + (v0 + w * x0) * t)`,
/// `v(t) = e^(-w t) * (v0 - w * (v0 + w * x0) * t)`.
/// Unconditionally stable for any `dt > 0` without overshoot from zero initial velocity.
pub(crate) fn step_critically_damped(x0: f32, v0: f32, omega: f32, dt: f32) -> (f32, f32) {
    let decay = (-omega * dt).exp();
    let c2 = v0 + omega * x0;
    let x = decay * (x0 + c2 * dt);
    let v = decay * (v0 - omega * c2 * dt);
    (x, v)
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
                assert!((35..=200).contains(&interval_ms));
            }
            other => panic!("expected StartCruise, got {other:?}"),
        }
        assert!(st.emitted_in_sequence);
        // Release after cruising stops timer without emitting an extra Nudge
        assert_eq!(st.end(), JoystickEvent::Stop);
    }

    #[test]
    fn retreat_into_nudge_band_after_cruise_never_double_steps_on_release() {
        let cfg = JoystickConfig::default();
        let mut st = JoystickState::default();
        st.begin(22.0, 22.0);
        assert!(matches!(
            st.update(44.0, 22.0, cfg),
            JoystickEvent::StartCruise {
                dir: JoystickDirection::Right,
                ..
            }
        ));
        // Retreat back into [deadzone, nudge_threshold) -> stops cruise timer
        assert_eq!(st.update(34.0, 22.0, cfg), JoystickEvent::Stop);
        assert!(!st.cruising);
        assert!(st.emitted_in_sequence);
        // Releasing now must return Stop, NOT a duplicate Nudge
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
    fn cruise_rate_scales_quadratically_within_bounds() {
        let cfg = JoystickConfig::default().with_max_hz(22.0);
        let slow = cruise_interval_ms(cfg.nudge_threshold_px, cfg);
        let mid_dist = (cfg.nudge_threshold_px + cfg.max_radius_px) * 0.5;
        let mid = cruise_interval_ms(mid_dist, cfg);
        let fast = cruise_interval_ms(cfg.max_radius_px, cfg);
        assert!(slow > mid && mid > fast);
        // Quadratic t=0.5 -> hz = 6 + 0.25*(22-6) = 10 Hz -> 100 ms (slower than linear 14 Hz / 71 ms)
        assert_eq!(mid, 100);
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

    #[test]
    fn critically_damped_spring_converges_under_severe_frame_drops() {
        let omega = 28.0_f32;
        for dt in [1.0 / 120.0_f32, 1.0 / 30.0, 0.05, 0.10, 0.25] {
            let mut x = 1.0_f32;
            let mut v = 0.0_f32;
            let mut settled = false;
            for _ in 0..200 {
                let (nx, nv) = step_critically_damped(x, v, omega, dt);
                assert!(nx.is_finite() && nv.is_finite());
                assert!(nx >= -1e-6 && nx <= x + 1e-6, "overshoot at dt={dt}: {x} -> {nx}");
                x = nx;
                v = nv;
                if x.abs() < 0.005 && v.abs() < 0.01 {
                    settled = true;
                    break;
                }
            }
            assert!(settled, "spring failed to settle at dt={dt}: x={x}, v={v}");
        }
    }
}

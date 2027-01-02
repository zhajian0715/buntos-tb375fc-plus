// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 화면 전체를 덮는 투명 레이어 창(모든 앱, 클립보드, 제어 센터 편집 등)에서 유리 패널이 놓인
//! 범위만 컴포지터에 흐림 영역(`ext_background_effect_v1`)으로 알린다.
//!
//! - `GSK_RENDERER=gl`에서는 셸 창이 dmabuf로 그려져 컴포지터가 CPU에서 알파 범위를 훑지 못하므로, 영역을
//!   알리지 않으면 화면 전체(TB375FC에서 2944×1840)를 흐림 대상으로 잡는다.
//! - GTK 4.24는 `ext_background_effect_manager_v1`이 보이면 표면마다 자체 효과 객체를 먼저 만들므로,
//!   셸 프로세스에서는 GDK 초기화 전에 `GDK_WAYLAND_DISABLE`로 GDK의 자동 바인딩을 끄고(자식 앱을 띄울 때는
//!   `app_launch_context`에서 원래 값을 되돌린다), 여기서 표면마다 효과 객체를 하나만 관리한다.

use std::{
    cell::RefCell,
    ffi::OsString,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gdk4_wayland::prelude::*;
use gtk4::{self as gtk, gdk, glib, prelude::*};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::ObjectId,
    protocol::{wl_callback, wl_compositor::WlCompositor, wl_region::WlRegion, wl_registry},
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::{self, ExtBackgroundEffectSurfaceV1},
};

const PROTOCOL_NAME: &str = "ext_background_effect_manager_v1";
const DISPLAY_DATA_KEY: &str = "buntos-blur-wayland-globals";
const WINDOW_DATA_KEY: &str = "buntos-blur-region-data";

/// `comp/src/blur.rs`의 3단계 dual-Kawase 흐림(`LEVELS = 3`, `OFFSET = 2.0`, 3회 축소 + 2회 확대 + 선형 보간
/// 합성 + `width / 8` 정수 나눗셈 UV 오차 < 7px)이 가장자리 픽셀 하나에 영향을 주는 물리 픽셀 상한은
/// `2.0 + 4.0 + 8.0 + 22.0 + 11.0 + 1.5 + 7.0 = 55.5px`이다. 8의 배수인 64 물리 픽셀 여백을 두어 어떤 배율에서도
/// 가장자리 클램핑 아티팩트가 생기지 않게 한다(scale 2.0에서는 논리 32px)
const BLUR_KERNEL_RADIUS_PHYSICAL: f64 = 64.0;

/// `.shown` 부착 지연(16ms, `launcher.rs:409`) + `transform` 전환 시간(`--duration: 200ms`, `tokens.css:136`) = 216ms가
/// 완전히 끝난 뒤 최종 배치를 한 번 더 확인하는 여유 시간
const POST_TRANSITION_SYNC: Duration = Duration::from_millis(260);

static ORIGINAL_GDK_WAYLAND_DISABLE: OnceLock<Option<OsString>> = OnceLock::new();

fn blur_margin_logical(surface_scale: f64) -> i32 {
    let scale = if surface_scale.is_finite() && surface_scale > 0.0 {
        surface_scale
    } else {
        1.0
    };
    (BLUR_KERNEL_RADIUS_PHYSICAL / scale).ceil().max(1.0) as i32
}

fn merge_gdk_wayland_disable(existing: Option<&str>) -> String {
    let mut parts: Vec<&str> = existing
        .unwrap_or("")
        .split([',', ':'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();
    if !parts.contains(&PROTOCOL_NAME) {
        parts.push(PROTOCOL_NAME);
    }
    parts.join(",")
}

/// GTK가 디스플레이를 열기 전(`main` 첫머리, 단일 스레드)에 불러 GDK 4.24가 표면마다 중복 효과 객체를
/// 만들지 않게 한다. 셸이 띄우는 앱에는 `restore_for_child_app`으로 원래 환경을 되돌린다
pub fn suppress_gdk_background_effect_for_shell() {
    let prev = std::env::var_os("GDK_WAYLAND_DISABLE");
    let _ = ORIGINAL_GDK_WAYLAND_DISABLE.set(prev.clone());
    let merged = merge_gdk_wayland_disable(prev.as_ref().and_then(|v| v.to_str()));
    // 안전: main() 시작 직후 어떤 스레드나 GTK 객체도 만들어지기 전에 한 번만 부른다
    unsafe {
        std::env::set_var("GDK_WAYLAND_DISABLE", merged);
    }
}

/// 셸이 실행하는 일반 GTK 4.24 앱은 `ext_background_effect_manager_v1`을 그대로 쓸 수 있게 되돌린다
pub fn restore_for_child_app(context: &gdk::AppLaunchContext) {
    match ORIGINAL_GDK_WAYLAND_DISABLE.get() {
        Some(Some(original)) => context.setenv("GDK_WAYLAND_DISABLE", original),
        Some(None) => context.unsetenv("GDK_WAYLAND_DISABLE"),
        None => {}
    }
}

#[derive(Default)]
struct RegistryState {
    compositor: Option<(u32, WlCompositor)>,
    manager: Option<(u32, u64, ExtBackgroundEffectManagerV1)>,
    next_generation: u64,
}

struct BlurGlobals {
    _connection: Connection,
    _registry: wl_registry::WlRegistry,
    queue: RefCell<EventQueue<RegistryState>>,
    state: RefCell<RegistryState>,
}

impl BlurGlobals {
    fn handles(
        &self,
    ) -> Option<(
        WlCompositor,
        ExtBackgroundEffectManagerV1,
        u64,
        QueueHandle<RegistryState>,
    )> {
        {
            let mut queue = self.queue.borrow_mut();
            let mut state = self.state.borrow_mut();
            let _ = queue.dispatch_pending(&mut state);
        }
        let state = self.state.borrow();
        let (_, compositor) = state.compositor.as_ref()?;
        let (_, generation, manager) = state.manager.as_ref()?;
        let qh = self.queue.borrow().handle();
        Some((compositor.clone(), manager.clone(), *generation, qh))
    }

    fn flush(&self) {
        let _ = self.queue.borrow().flush();
    }
}

impl Dispatch<wl_callback::WlCallback, Arc<AtomicBool>> for RegistryState {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        ready: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        ready.store(true, Ordering::Release);
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some((name, registry.bind(name, version.min(4), qh, ())));
                }
                PROTOCOL_NAME => {
                    state.next_generation = state.next_generation.wrapping_add(1).max(1);
                    let generation = state.next_generation;
                    state.manager =
                        Some((name, generation, registry.bind(name, 1, qh, ())));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if state
                    .manager
                    .as_ref()
                    .is_some_and(|(id, _, _)| *id == name)
                {
                    state.manager = None;
                }
                if state.compositor.as_ref().is_some_and(|(id, _)| *id == name) {
                    state.compositor = None;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCompositor, ()> for RegistryState {
    fn event(
        _: &mut Self,
        _: &WlCompositor,
        _: <WlCompositor as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlRegion, ()> for RegistryState {
    fn event(
        _: &mut Self,
        _: &WlRegion,
        _: <WlRegion as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for RegistryState {
    fn event(
        _: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        _: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtBackgroundEffectSurfaceV1, ()> for RegistryState {
    fn event(
        _: &mut Self,
        _: &ExtBackgroundEffectSurfaceV1,
        _: ext_background_effect_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// 셸이 뜰 때 미리 레지스트리를 읽어 두어 첫 오버레이 창을 띄울 때 roundtrip 지연을 피한다
pub fn warm_up(display: &gdk::Display) {
    let _ = globals(display);
}

/// 캐시 수명을 외부 포인터 ID가 아니라 `gdk::Display` GObject 인스턴스 자체에 묶는다.
/// 흐림이 꺼져 `ext_background_effect_manager_v1`이 없더라도 살아 있는 레지스트리 큐를 유지해 매번 동기 roundtrip을
/// 반복하지 않고, 나중에 글로벌이 광고·제거되면 `dispatch_pending`으로 즉시 반영한다.
fn globals(display: &gdk::Display) -> Option<Rc<BlurGlobals>> {
    unsafe {
        if let Some(existing) = display.data::<Rc<BlurGlobals>>(DISPLAY_DATA_KEY) {
            return Some(existing.as_ref().clone());
        }
    }
    let wayland = display.downcast_ref::<gdk4_wayland::WaylandDisplay>()?;
    let wl_display = wayland.wl_display()?;
    let connected = connect_globals(&wl_display)?;
    unsafe {
        display.set_data(DISPLAY_DATA_KEY, connected.clone());
    }
    display.connect_closed(|closed_display, _| unsafe {
        let _ = closed_display.steal_data::<Rc<BlurGlobals>>(DISPLAY_DATA_KEY);
    });
    Some(connected)
}

fn connect_globals(
    wl_display: &wayland_client::protocol::wl_display::WlDisplay,
) -> Option<Rc<BlurGlobals>> {
    let connection = Connection::from_backend(wl_display.backend().upgrade()?);
    let mut queue = connection.new_event_queue();
    let mut state = RegistryState::default();
    let registry = wl_display.get_registry(&queue.handle(), ());
    queue.roundtrip(&mut state).ok()?;
    Some(Rc::new(BlurGlobals {
        _connection: connection,
        _registry: registry,
        queue: RefCell::new(queue),
        state: RefCell::new(state),
    }))
}

struct ActiveEffect {
    surface_id: ObjectId,
    manager_generation: u64,
    effect: ExtBackgroundEffectSurfaceV1,
    last_rects: Option<Vec<(i32, i32, i32, i32)>>,
}

impl ActiveEffect {
    fn destroy(self) {
        self.effect.destroy();
    }
}

/// CSS `transform: scale(0.97)` 전환 중에도 위젯 자신의 border-box 크기(`self_border_w`, `self_border_h`: 패딩과 테두리 포함)를
/// 중심 기준으로 유지해, 열리는 애니메이션 동안 흐림 FBO가 다시 만들어지거나 가장자리가 잘리지 않게 한다
fn widget_blur_rect(
    bounds_x: f32,
    bounds_y: f32,
    bounds_w: f32,
    bounds_h: f32,
    self_border_w: f32,
    self_border_h: f32,
    (dx, dy): (f64, f64),
    margin_px: i32,
) -> Option<(i32, i32, i32, i32)> {
    let raw_w = f64::from(bounds_w).max(f64::from(self_border_w));
    let raw_h = f64::from(bounds_h).max(f64::from(self_border_h));
    if raw_w <= 0.0 || raw_h <= 0.0 {
        return None;
    }
    let cx = f64::from(bounds_x) + f64::from(bounds_w) * 0.5;
    let cy = f64::from(bounds_y) + f64::from(bounds_h) * 0.5;
    let x0 = (cx - raw_w * 0.5 + dx).floor() as i32 - margin_px;
    let y0 = (cy - raw_h * 0.5 + dy).floor() as i32 - margin_px;
    let x1 = (cx + raw_w * 0.5 + dx).ceil() as i32 + margin_px;
    let y1 = (cy + raw_h * 0.5 + dy).ceil() as i32 + margin_px;
    Some((x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)))
}

fn collect_widget_rects(
    window: &gtk::ApplicationWindow,
    surface: &gdk::Surface,
    custom_targets: Option<&[gtk::Widget]>,
) -> Vec<(i32, i32, i32, i32)> {
    let offset = window.surface_transform();
    let margin_px = blur_margin_logical(surface.scale());
    let measure = |widget: &gtk::Widget| -> Option<(i32, i32, i32, i32)> {
        if !widget.is_visible() {
            return None;
        }
        let in_win = widget.compute_bounds(window)?;
        let own = widget.compute_bounds(widget)?;
        widget_blur_rect(
            in_win.x(),
            in_win.y(),
            in_win.width(),
            in_win.height(),
            own.width(),
            own.height(),
            offset,
            margin_px,
        )
    };

    let mut rects = Vec::new();
    match custom_targets {
        Some(widgets) => {
            for widget in widgets {
                if widget.downcast_ref::<gtk::Fixed>().is_some() {
                    let mut child = widget.first_child();
                    while let Some(item) = child {
                        if let Some(rect) = measure(&item) {
                            rects.push(rect);
                        }
                        child = item.next_sibling();
                    }
                } else if let Some(rect) = measure(widget) {
                    rects.push(rect);
                }
            }
        }
        None => {
            if let Some(child) = window.child()
                && let Some(rect) = measure(&child)
            {
                rects.push(rect);
            }
        }
    }
    rects
}

#[derive(Default)]
struct WindowBlurData {
    active: RefCell<Option<ActiveEffect>>,
    targets: RefCell<Option<Vec<gtk::Widget>>>,
    layout_handler: RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>,
    post_map_timer: RefCell<Option<glib::SourceId>>,
}

impl WindowBlurData {
    fn cancel_post_map_timer(&self) {
        if let Some(source_id) = self.post_map_timer.borrow_mut().take() {
            source_id.remove();
        }
    }
}

fn window_data(window: &gtk::ApplicationWindow) -> Rc<WindowBlurData> {
    unsafe {
        if let Some(existing) = window.data::<Rc<WindowBlurData>>(WINDOW_DATA_KEY) {
            return existing.as_ref().clone();
        }
        let data = Rc::new(WindowBlurData::default());
        window.set_data(WINDOW_DATA_KEY, data.clone());
        data
    }
}

fn sync_window_blur(
    window: &gtk::ApplicationWindow,
    data: &WindowBlurData,
    in_layout_phase: bool,
) {
    if !window.is_mapped() {
        return;
    }
    let Some(surface) = window.surface() else {
        return;
    };
    let Some(wayland_surface) = surface.downcast_ref::<gdk4_wayland::WaylandSurface>() else {
        return;
    };
    let Some(wl_surface) = wayland_surface.wl_surface() else {
        return;
    };
    let Some(globals) = globals(&WidgetExt::display(window)) else {
        return;
    };
    let Some((compositor, manager, manager_generation, qh)) = globals.handles() else {
        let mut guard = data.active.borrow_mut();
        if let Some(prev) = guard.take() {
            prev.destroy();
            globals.flush();
            if !in_layout_phase {
                surface.queue_render();
            }
        }
        return;
    };

    let targets = data.targets.borrow();
    let rects = collect_widget_rects(window, &surface, targets.as_deref());

    let surface_id = wl_surface.id();
    let mut guard = data.active.borrow_mut();
    if guard.as_ref().is_some_and(|current| {
        current.surface_id != surface_id || current.manager_generation != manager_generation
    }) && let Some(prev) = guard.take()
    {
        prev.destroy();
    }
    let entry = guard.get_or_insert_with(|| ActiveEffect {
        surface_id,
        manager_generation,
        effect: manager.get_background_effect(&wl_surface, &qh, ()),
        last_rects: None,
    });
    if entry.last_rects.as_ref() == Some(&rects) {
        return;
    }
    entry.last_rects = Some(rects.clone());
    // Clear the previous panel when switching to a non-blurred mode.
    // An empty region cannot be used to enable glass on a full-size canvas.
    let region = compositor.create_region(&qh, ());
    for &(x, y, w, h) in &rects {
        region.add(x, y, w, h);
    }
    entry.effect.set_blur_region(Some(&region));
    region.destroy();
    globals.flush();
    // `set_blur_region`은 더블버퍼 상태이므로 `GdkSurface::layout` 밖(타이머·초기 설정)에서 바뀐 경우에는
    // GDK 프레임 클록에 다음 커밋을 요청해 즉시 반영되게 한다
    if !in_layout_phase {
        surface.queue_render();
    }
}

/// GTK may finish painting before GDK commits the new buffer. Wait for the
/// compositor to consume a commit carrying the updated region. GDK reads the
/// shared connection, so only dispatch already queued events here.
pub fn after_region_commit(
    window: &gtk::ApplicationWindow,
    apply: impl Fn() + 'static,
) -> Option<gtk::TickCallbackId> {
    let surface = window
        .surface()?
        .downcast::<gdk4_wayland::WaylandSurface>()
        .ok()?;
    let wl_surface = surface.wl_surface()?;
    let globals = globals(&WidgetExt::display(window))?;
    let data = window_data(window);
    let ready = Arc::new(AtomicBool::new(false));
    let requested = std::cell::Cell::new(false);
    let started = std::time::Instant::now();
    window.queue_draw();
    Some(window.add_tick_callback(move |window, _| {
        let Some((_, _, _, qh)) = globals.handles() else {
            apply();
            return glib::ControlFlow::Break;
        };
        // A compositor can withhold callbacks for covered surfaces. Stop
        // requesting ticks in that case and restore normal docked presentation.
        if ready.load(Ordering::Acquire) || started.elapsed() >= Duration::from_secs(1) {
            apply();
            return glib::ControlFlow::Break;
        }
        if !requested.get() {
            sync_window_blur(window, &data, false);
            if data.active.borrow().as_ref().is_some_and(|effect| {
                effect.last_rects.as_ref().is_some_and(|r| !r.is_empty())
            }) {
                wl_surface.frame(&qh, ready.clone());
                globals.flush();
                requested.set(true);
                window.queue_draw();
            }
        }
        glib::ControlFlow::Continue
    }))
}

/// 오버레이 창의 흐림 대상 위젯들을 직접 지정한다(제어 센터 편집의 갤러리·보드·끌기 타일 등)
pub fn set_blur_widgets<I>(window: &gtk::ApplicationWindow, widgets: I)
where
    I: IntoIterator<Item = gtk::Widget>,
{
    let data = window_data(window);
    *data.targets.borrow_mut() = Some(widgets.into_iter().collect());
    sync_window_blur(window, &data, false);
}

/// 투명 오버레이 창의 배경 흐림 범위를 그 자식 위젯(가운데 패널) 자리로 묶는다
pub fn clip_blur_to_child(window: &gtk::ApplicationWindow) {
    let data = window_data(window);

    {
        let data = data.clone();
        window.connect_realize(move |window| {
            let Some(surface) = window.surface() else {
                return;
            };
            let weak = window.downgrade();
            let data_for_layout = data.clone();
            // A GtkFixed can move children without resizing its surface. Read
            // their allocations after GTK layout and before the same frame's
            // paint/commit. This never requests a continuous frame clock.
            let clock = surface.frame_clock();
            let id = clock.connect_local("layout", true, move |_| {
                if let Some(window) = weak.upgrade() {
                    sync_window_blur(&window, &data_for_layout, true);
                }
                None
            });
            *data.layout_handler.borrow_mut() = Some((clock, id));
        });
    }

    {
        let data = data.clone();
        window.connect_map(move |window| {
            data.cancel_post_map_timer();
            sync_window_blur(window, &data, false);
            let weak = window.downgrade();
            let data_after = data.clone();
            let source_id = glib::timeout_add_local_once(POST_TRANSITION_SYNC, move || {
                let _ = data_after.post_map_timer.borrow_mut().take();
                if let Some(window) = weak.upgrade() {
                    sync_window_blur(&window, &data_after, false);
                }
            });
            *data.post_map_timer.borrow_mut() = Some(source_id);
        });
    }

    {
        let data = data.clone();
        window.connect_unmap(move |window| {
            data.cancel_post_map_timer();
            if let Some(prev) = data.active.borrow_mut().take() {
                prev.destroy();
                if let Some(globals) = globals(&WidgetExt::display(window)) {
                    globals.flush();
                }
            }
        });
    }

    window.connect_unrealize(move |window| {
        data.cancel_post_map_timer();
        if let Some((clock, id)) = data.layout_handler.borrow_mut().take() {
            clock.disconnect(id);
        }
        if let Some(prev) = data.active.borrow_mut().take() {
            prev.destroy();
            if let Some(globals) = globals(&WidgetExt::display(window)) {
                globals.flush();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_canvas_tracks_visible_controls_after_layout() {
        // GTK initialisation belongs to one thread. Run this fixture in its
        // own process even when cargo runs the other shell tests in parallel.
        const CHILD: &str = "BUNT_BLUR_CANVAS_TEST";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "blur_region::tests::fixed_canvas_tracks_visible_controls_after_layout"])
                .env(CHILD, "1")
                .env("GSK_RENDERER", "cairo")
                .status()
                .unwrap();
            assert!(result.success());
            return;
        }
        if gtk::init().is_err() {
            eprintln!("no display: skipping the GTK canvas fixture");
            return;
        }
        let window = gtk::ApplicationWindow::builder()
            .decorated(false)
            .default_width(900)
            .default_height(640)
            .build();
        let canvas = gtk::Fixed::new();
        let handle = gtk::DrawingArea::new();
        handle.set_size_request(44, 44);
        let menu = gtk::DrawingArea::new();
        menu.set_size_request(280, 200);
        menu.set_visible(false);
        canvas.put(&handle, 100., 120.);
        canvas.put(&menu, 200., 160.);
        window.set_child(Some(&canvas));
        clip_blur_to_child(&window);
        set_blur_widgets(&window, [canvas.clone().upcast()]);
        window.present();
        let data = window_data(&window);
        let rects = || {
            collect_widget_rects(&window, &window.surface().unwrap(), data.targets.borrow().as_deref())
        };
        let wait = |done: &dyn Fn() -> bool| {
            let start = std::time::Instant::now();
            while !done() && start.elapsed() < Duration::from_secs(3) {
                glib::MainContext::default().iteration(false);
            }
            assert!(done());
        };
        wait(&|| handle.width() == 44);
        let before = rects();
        assert_eq!(before.len(), 1);
        assert!(before[0].2 < 200 && before[0].3 < 200);
        canvas.move_(&handle, 600., 320.);
        menu.set_visible(true);
        wait(&|| menu.width() == 280 && rects()[0].0 == before[0].0 + 500);
        assert_eq!(rects().len(), 2);
        menu.set_visible(false);
        assert_eq!(rects().len(), 1);
        handle.set_visible(false);
        assert!(rects().is_empty());
        window.destroy();
    }

    #[test]
    fn blur_margin_covers_full_dual_kawase_footprint_across_scales() {
        // 3단계 dual-Kawase(OFFSET=2.0) 6패스 물리 샘플 반경 상한 55.5px보다 항상 커야 한다
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0] {
            let logical = blur_margin_logical(scale);
            let physical = f64::from(logical) * scale;
            assert!(
                physical >= 64.0,
                "scale={scale} gave logical={logical} ({physical}px < 64px)"
            );
        }
        assert_eq!(blur_margin_logical(2.0), 32);
        assert_eq!(blur_margin_logical(1.0), 64);
    }

    #[test]
    fn widget_blur_rect_preserves_full_border_box_even_when_content_box_is_smaller() {
        let margin = blur_margin_logical(2.0);
        let w_scaled = 860.0_f32 * 0.97;
        let h_scaled = 620.0_f32 * 0.97;
        let x_scaled = 736.0 - w_scaled * 0.5;
        let y_scaled = 460.0 - h_scaled * 0.5;
        let scaled = widget_blur_rect(
            x_scaled,
            y_scaled,
            w_scaled,
            h_scaled,
            860.0,
            620.0,
            (0.0, 0.0),
            margin,
        );
        let full = widget_blur_rect(306.0, 150.0, 860.0, 620.0, 860.0, 620.0, (0.0, 0.0), margin);
        assert_eq!(
            scaled,
            Some((
                306 - margin,
                150 - margin,
                860 + margin * 2,
                620 + margin * 2,
            ))
        );
        assert_eq!(scaled, full);
    }

    #[test]
    fn widget_blur_rect_rounds_both_edges_outward_for_fractional_positions() {
        let margin = 32;
        let rect =
            widget_blur_rect(10.3, 20.7, 100.4, 50.4, 100.4, 50.4, (0.0, 0.0), margin).unwrap();
        assert_eq!(rect.0, 10 - margin);
        assert_eq!(rect.1, 20 - margin);
        assert_eq!(rect.0 + rect.2, 111 + margin);
        assert_eq!(rect.1 + rect.3, 72 + margin);
    }

    #[test]
    fn widget_blur_rect_rejects_empty_allocations() {
        assert_eq!(
            widget_blur_rect(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, (0.0, 0.0), 32),
            None
        );
    }

    #[test]
    fn gdk_wayland_disable_merges_without_duplicates() {
        assert_eq!(merge_gdk_wayland_disable(None), PROTOCOL_NAME);
        assert_eq!(merge_gdk_wayland_disable(Some("")), PROTOCOL_NAME);
        assert_eq!(
            merge_gdk_wayland_disable(Some("wp_fractional_scale_v1")),
            format!("wp_fractional_scale_v1,{PROTOCOL_NAME}")
        );
        assert_eq!(
            merge_gdk_wayland_disable(Some(
                "wp_fractional_scale_v1,ext_background_effect_manager_v1"
            )),
            "wp_fractional_scale_v1,ext_background_effect_manager_v1"
        );
    }
}

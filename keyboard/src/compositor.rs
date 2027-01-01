// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 컴포지터의 셸 전용 화면 키보드 프로토콜 `bunt_osk_v1`의 클라이언트 쪽 (comp/protocols/bunt-osk-v1.xml, 서버 쪽은
//! comp/src/osk.rs). 셸(bunt-shell)과 로그인 화면(bunt-greeter)은 컴포지터가 셸로 띄운 특권 클라이언트라 이 전역을
//! 본다. 앱은 보지 못한다.
//!
//! - 키: 누른 키를 `press`로 보낸다. 컴포지터가 실제 키보드처럼 넣어 입력기(fcitx5)의 키보드 잡기를 거치므로 한글이
//!   조합된다. 요청은 보낸 차례로 처리되므로 답을 기다리지 않는다.
//! - 글 입력 상태, 단축 줄에 내놓을 명령, 눌린 칸: 셸만 받는다([`CompositorKeyboard::watch_text_input`]). 로그인 화면은
//!   제 창의 글 칸을 본다(embed.rs).
//! - 후보(판 2): 키보드가 떠 있는 동안 입력기의 후보를 받아 윗줄에 보이고, 고른 것을 돌려보낸다. 셸만 쓴다.
//! - GTK와 같은 Wayland 연결을 쓴다. 소켓은 GTK가 읽고, 이 객체의 이벤트는 따로 둔 큐에 쌓인다.
//!   [`CompositorKeyboard::take_text_input`]이 그 큐를 처리한다(shell/src/toplevels.rs와 같은 방법).
//! - 바꾼 점: 처음에는 세션 버스의 셸 전용 메서드(`PressOnScreenKeys`)로 보냈다. 같은 사용자의 프로그램이 세션
//!   버스를 엿볼 수 있어(BecomeMonitor, dbus-monitor) 화면 키보드로 친 암호가 보였다.

use std::{cell::RefCell, rc::Rc};

use gtk4::{gdk, prelude::*};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, protocol::wl_registry};

use crate::{Candidates, Commands, KeySink, Output};

use protocol::bunt_osk_v1::{self, BuntOskV1};

/// bunt_osk_v1의 클라이언트 쪽 (wayland-protocols처럼 XML에서 만든다)
mod protocol {
    #![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
    #![allow(non_upper_case_globals, non_snake_case, unused_imports)]
    #![allow(missing_docs, clippy::all)]

    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        // 만든 코드가 wayland_backend::protocol을 부른다. wayland-client가 그 모듈을 다시 내보낸다
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("../comp/protocols/bunt-osk-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("../comp/protocols/bunt-osk-v1.xml");

    // XML을 고치면 다시 빌드한다. proc macro가 읽은 파일은 cargo가 모른다
    const _: &str = include_str!("../../comp/protocols/bunt-osk-v1.xml");
}

/// 이 크레이트가 아는 판
const VERSION: u32 = 4;

/// press_chord에 실어 보낼 수정 키 조합 (bunt_osk_v1 v4)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChordModifiers(u32);

impl ChordModifiers {
    pub const EMPTY: Self = Self(0);
    pub const SHIFT: Self = Self(1);
    pub const CTRL: Self = Self(2);
    pub const ALT: Self = Self(4);
    pub const SUPER: Self = Self(8);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }
}

/// 화면 키보드·퀵 런처가 요청할 창 배치 동작 (bunt_osk_v1 v4)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    TileLeft,
    TileRight,
    Maximize,
    Restore,
}

impl WindowAction {
    fn to_protocol(self) -> bunt_osk_v1::WindowActionKind {
        match self {
            Self::TileLeft => bunt_osk_v1::WindowActionKind::TileLeft,
            Self::TileRight => bunt_osk_v1::WindowActionKind::TileRight,
            Self::Maximize => bunt_osk_v1::WindowActionKind::Maximize,
            Self::Restore => bunt_osk_v1::WindowActionKind::Restore,
        }
    }
}

/// 좌우 가장자리 방향 (bunt_osk_v1 v4)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeSide {
    Left,
    Right,
}

/// 좌우 가장자리 안쪽 당기기 종류 (bunt_osk_v1 v4)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgePullKind {
    ShortOsk,
    LongRadial,
}

/// 추정 파지 방향 (bunt_osk_v1 v4)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GripSide {
    #[default]
    Unknown,
    Left,
    Right,
    Both,
}

/// 화면 키보드의 표시 형태 (bunt_osk_v1 v3)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OskMode {
    /// 화면 아래에 붙어 창 자리를 줄인다
    #[default]
    Docked,
    /// 화면 위에 떠 다니며 창 자리를 줄이지 않는다
    Floating,
    /// 좌우로 갈라져 떠 다니며 창 자리를 줄이지 않는다
    Split,
}

impl OskMode {
    fn to_protocol(self) -> bunt_osk_v1::Mode {
        match self {
            Self::Docked => bunt_osk_v1::Mode::Docked,
            Self::Floating => bunt_osk_v1::Mode::Floating,
            Self::Split => bunt_osk_v1::Mode::Split,
        }
    }
}

/// 컴포지터가 셸에 알린 글 입력 소식
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    /// 키보드 포커스를 가진 앱의 글 입력이 켜졌거나 꺼졌다
    Changed(bool),
    /// 그 글 칸의 단축 줄에 내놓을 명령
    Commands(Commands),
    /// 사람이 그 앱의 글 칸을 눌렀다
    Tapped,
    /// 입력기의 후보가 바뀌었다
    Candidates(Candidates),
    /// 입력기가 조합 중인 글자(preedit)를 표시하고 있는지 (v3)
    Preedit(bool),
    /// 현재 입력 칸이 빠른 붙여넣기 칩을 허용하는지 및 포커스 세대 번호 (v3, fail-closed)
    QuickPasteEligible { eligible: bool, generation: u32 },
    /// 하단 55% 좌우 가장자리 안쪽 당기기 제스처 (v4)
    EdgePull {
        side: EdgeSide,
        kind: EdgePullKind,
        y_px: i32,
    },
    /// 최근 터치 분포로 추정한 파지 방향 (v4)
    GripHint(GripSide),
    /// 스타일러스와 손가락 터치 전환 (v4)
    InputDeviceHint { stylus: bool },
    /// 활성 글 커서 전역 논리 사각형 (v4, 미상 시 None)
    CursorRect(Option<(i32, i32, i32, i32)>),
    /// 현재 키보드 포커스 창의 문맥과 세대 번호 (v4)
    FocusContext {
        generation: u32,
        app_id: String,
        is_terminal: bool,
        is_secret: bool,
    },
}

/// 컴포지터의 화면 키보드. 복제해도 같은 연결을 가리킨다. 버릴 때 destroy를 보내지 않는다: 연결은 GTK의 것이라
/// 프로그램이 끝날 때 이미 닫혔을 수 있고, 연결이 끊기면 컴포지터가 객체를 치운다(toplevels.rs와 같다)
#[derive(Clone)]
pub struct CompositorKeyboard(Rc<Inner>);

struct Inner {
    connection: Connection,
    osk: BuntOskV1,
    queue: RefCell<EventQueue<Events>>,
    events: RefCell<Events>,
}

/// 이 연결의 큐가 처리한 것
#[derive(Default)]
struct Events {
    /// 레지스트리에서 찾은 전역
    osk: Option<BuntOskV1>,
    /// 받은 글 입력 소식 (받은 차례)
    text_input: Vec<TextInputEvent>,
    /// 다음 candidates에 들 후보
    candidates: Vec<String>,
}

impl CompositorKeyboard {
    /// GTK의 Wayland 연결에서 화면 키보드 프로토콜을 찾는다. 컴포지터가 주지 않으면(컴포지터가 셸로 띄우지 않았다,
    /// Wayland가 아니다) None이다
    pub fn connect(display: &gdk::Display) -> Option<Self> {
        let wayland = display.downcast_ref::<gdk4_wayland::WaylandDisplay>()?;
        let wl_display = wayland.wl_display()?;
        Self::bind(Connection::from_backend(wl_display.backend().upgrade()?))
    }

    fn bind(connection: Connection) -> Option<Self> {
        let mut queue = connection.new_event_queue();
        let mut events = Events::default();
        connection.display().get_registry(&queue.handle(), ());
        queue.roundtrip(&mut events).ok()?;
        let osk = events.osk.clone()?;
        Some(Self(Rc::new(Inner {
            connection,
            osk,
            queue: RefCell::new(queue),
            events: RefCell::new(events),
        })))
    }

    /// 글 입력 상태를 받기 시작한다. 컴포지터는 지금 상태를 바로 보내고, 바뀔 때마다 다시 보낸다
    pub fn watch_text_input(&self) {
        self.0.osk.watch_text_input();
        self.flush();
    }

    /// GTK가 소켓에서 읽어 둔 이벤트를 처리하고, 그사이 받은 글 입력 소식을 받은 차례로 돌려준다
    pub fn take_text_input(&self) -> Vec<TextInputEvent> {
        let mut events = self.0.events.borrow_mut();
        if let Err(err) = self.0.queue.borrow_mut().dispatch_pending(&mut events) {
            eprintln!("bunt-keyboard: the on-screen keyboard protocol: {err}");
        }
        std::mem::take(&mut events.text_input)
    }

    /// 키보드가 떠서 후보를 보일 수 있는지 알린다. 컴포지터는 그동안에만 후보를 보내고 입력기의 후보 창을 막는다. 옛
    /// 컴포지터(판 1)에는 없는 요청이라 보내지 않는다: 입력기가 후보 창을 띄운다
    pub fn show_candidates(&self, shown: bool) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_SHOW_CANDIDATES_SINCE {
            self.0.osk.show_candidates(u32::from(shown));
            self.flush();
        }
    }

    /// 후보를 골랐다. 그사이 후보가 바뀌었으면 컴포지터가 버린다
    pub fn select_candidate(&self, serial: u32, index: u32) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_SELECT_CANDIDATE_SINCE {
            self.0.osk.select_candidate(serial, index);
            self.flush();
        }
    }

    /// 컴포지터가 v3 표시 형태 전환(Floating/Split/blur)과 빠른 붙여넣기 정책을 지원하는지
    pub fn supports_presentation(&self) -> bool {
        self.0.osk.version() >= bunt_osk_v1::REQ_SET_PRESENTATION_SINCE
    }

    /// 화면 키보드의 표시 형태(Docked/Floating/Split)와 컴포지터 배경 블러 여부를 알린다.
    /// 옛 컴포지터(판 1~2)에는 없는 요청이라 보내지 않는다
    pub fn set_presentation(&self, mode: OskMode, blur: bool) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_SET_PRESENTATION_SINCE {
            self.0
                .osk
                .set_presentation(mode.to_protocol(), u32::from(blur));
            self.flush();
        }
    }

    /// 빠른 붙여넣기 칩 실행 요청. 컴포지터가 실행 시점에 포커스 세대·클립보드 선택 토큰·암호·터미널·조합 여부를 다시 확인한다.
    /// 옛 컴포지터(판 1~2)에서는 fail-closed로 아무 것도 보내지 않는다
    pub fn quick_paste(&self, generation: u32, selection_token: u32) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_QUICK_PASTE_SINCE {
            self.0.osk.quick_paste(generation, selection_token);
            self.flush();
        }
    }

    /// 컴포지터가 v4 태블릿 확장(chord, commit_text, scroll_axis, window_action)을 지원하는지
    pub fn supports_v4(&self) -> bool {
        self.0.osk.version() >= bunt_osk_v1::REQ_PRESS_CHORD_SINCE
    }

    /// 수정 키 조합(press_chord)을 보낸다 (v4)
    pub fn press_chord(&self, mods: ChordModifiers, key: &str) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_PRESS_CHORD_SINCE {
            self.0.osk.press_chord(mods.bits(), key.to_string());
            self.flush();
        }
    }

    /// 활성 안전 글 입력 칸에 짧은 텍스트 조각을 확정 입력한다 (v4, fail-closed)
    pub fn commit_text(&self, generation: u32, text: &str) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_COMMIT_TEXT_SINCE {
            self.0.osk.commit_text(generation, text.to_string());
            self.flush();
        }
    }

    /// 조이스틱 스크롤 모드에서 가상 휠 축 이벤트를 보낸다 (v4)
    pub fn scroll_axis(&self, dx_v120: i32, dy_v120: i32) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_SCROLL_AXIS_SINCE {
            self.0.osk.scroll_axis(dx_v120, dy_v120);
            self.flush();
        }
    }

    /// 활성 창에 타일링·최대화·복원 동작을 요청한다 (v4)
    pub fn window_action(&self, action: WindowAction) {
        if self.0.osk.version() >= bunt_osk_v1::REQ_WINDOW_ACTION_SINCE {
            self.0.osk.window_action(action.to_protocol());
            self.flush();
        }
    }

    fn flush(&self) {
        if let Err(err) = self.0.connection.flush() {
            eprintln!("bunt-keyboard: the on-screen keyboard protocol: {err}");
        }
    }
}

impl KeySink for CompositorKeyboard {
    fn send(&self, output: Output) {
        self.0.osk.press(output.key_name());
        self.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Events {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _connection: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == BuntOskV1::interface().name
            && state.osk.is_none()
        {
            state.osk = Some(registry.bind(name, version.min(VERSION), handle, ()));
        }
    }
}

impl Dispatch<BuntOskV1, ()> for Events {
    fn event(
        state: &mut Self,
        _osk: &BuntOskV1,
        event: bunt_osk_v1::Event,
        _data: &(),
        _connection: &Connection,
        _handle: &QueueHandle<Self>,
    ) {
        state.text_input.push(match event {
            bunt_osk_v1::Event::TextInput { active } => TextInputEvent::Changed(active != 0),
            bunt_osk_v1::Event::EditCommands { cut, copy, paste } => {
                TextInputEvent::Commands(Commands {
                    cut: cut != 0,
                    copy: copy != 0,
                    paste: paste != 0,
                })
            }
            bunt_osk_v1::Event::Tapped => TextInputEvent::Tapped,
            bunt_osk_v1::Event::Candidate { text } => {
                state.candidates.push(text);
                return;
            }
            bunt_osk_v1::Event::Candidates {
                serial,
                highlighted,
            } => TextInputEvent::Candidates(Candidates {
                serial,
                texts: std::mem::take(&mut state.candidates),
                highlighted: usize::try_from(highlighted).ok(),
            }),
            bunt_osk_v1::Event::Preedit { active } => TextInputEvent::Preedit(active != 0),
            bunt_osk_v1::Event::QuickPasteEligible {
                eligible,
                generation,
            } => TextInputEvent::QuickPasteEligible {
                eligible: eligible != 0,
                generation,
            },
            bunt_osk_v1::Event::EdgePull { side, kind, y_px } => {
                let side = match side {
                    wayland_client::WEnum::Value(bunt_osk_v1::EdgeSide::Left) => EdgeSide::Left,
                    wayland_client::WEnum::Value(bunt_osk_v1::EdgeSide::Right) => EdgeSide::Right,
                    wayland_client::WEnum::Unknown(_) => return,
                };
                let kind = match kind {
                    wayland_client::WEnum::Value(bunt_osk_v1::EdgePullKind::ShortOsk) => {
                        EdgePullKind::ShortOsk
                    }
                    wayland_client::WEnum::Value(bunt_osk_v1::EdgePullKind::LongRadial) => {
                        EdgePullKind::LongRadial
                    }
                    wayland_client::WEnum::Unknown(_) => return,
                };
                TextInputEvent::EdgePull { side, kind, y_px }
            }
            bunt_osk_v1::Event::GripHint { side } => {
                let side = match side {
                    wayland_client::WEnum::Value(bunt_osk_v1::GripSide::Unknown) => {
                        GripSide::Unknown
                    }
                    wayland_client::WEnum::Value(bunt_osk_v1::GripSide::Left) => GripSide::Left,
                    wayland_client::WEnum::Value(bunt_osk_v1::GripSide::Right) => GripSide::Right,
                    wayland_client::WEnum::Value(bunt_osk_v1::GripSide::Both) => GripSide::Both,
                    wayland_client::WEnum::Unknown(_) => return,
                };
                TextInputEvent::GripHint(side)
            }
            bunt_osk_v1::Event::InputDeviceHint { stylus } => TextInputEvent::InputDeviceHint {
                stylus: stylus != 0,
            },
            bunt_osk_v1::Event::CursorRect {
                x,
                y,
                width,
                height,
            } => TextInputEvent::CursorRect(if width >= 0 && height > 0 {
                Some((x, y, width, height))
            } else {
                None
            }),
            bunt_osk_v1::Event::FocusContext {
                generation,
                app_id,
                is_terminal,
                is_secret,
            } => TextInputEvent::FocusContext {
                generation,
                app_id,
                is_terminal: is_terminal != 0,
                is_secret: is_secret != 0,
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::net::UnixStream,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use wayland_server::{Client, DataInit, Display, DisplayHandle, GlobalDispatch, New, Resource};

    use super::*;
    use crate::Command;

    /// 시험용 컴포지터의 bunt_osk_v1 (comp/src/osk.rs와 같은 XML)
    mod server {
        #![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
        #![allow(non_upper_case_globals, non_snake_case, unused_imports)]
        #![allow(missing_docs, clippy::all)]

        use wayland_server;
        use wayland_server::protocol::*;

        pub mod __interfaces {
            use wayland_server::backend as wayland_backend;
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("../comp/protocols/bunt-osk-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("../comp/protocols/bunt-osk-v1.xml");
    }

    use server::bunt_osk_v1::{self as served, BuntOskV1 as ServedOsk};

    /// 시험용 컴포지터: 받은 키를 적고, 시험이 시키면 글 입력 상태를 보낸다
    #[derive(Default)]
    struct Compositor {
        pressed: Arc<Mutex<Vec<String>>>,
        watchers: Vec<ServedOsk>,
    }

    impl GlobalDispatch<ServedOsk, ()> for Compositor {
        fn bind(
            _state: &mut Self,
            _display: &DisplayHandle,
            _client: &Client,
            resource: New<ServedOsk>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl wayland_server::Dispatch<ServedOsk, ()> for Compositor {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &ServedOsk,
            request: served::Request,
            _data: &(),
            _display: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                served::Request::Press { key } => state.pressed.lock().unwrap().push(key),
                served::Request::WatchTextInput => {
                    resource.text_input(0);
                    state.watchers.push(resource.clone());
                }
                // 후보의 요청도 키와 같은 곳에 적는다. 차례를 함께 본다
                served::Request::ShowCandidates { shown } => {
                    let mut pressed = state.pressed.lock().unwrap();
                    pressed.push(format!("show {shown}"));
                }
                served::Request::SelectCandidate { serial, index } => {
                    let mut pressed = state.pressed.lock().unwrap();
                    pressed.push(format!("select {serial} {index}"));
                }
                served::Request::SetPresentation { mode, blur } => {
                    let mode_name = match mode {
                        wayland_server::WEnum::Value(served::Mode::Docked) => "docked",
                        wayland_server::WEnum::Value(served::Mode::Floating) => "floating",
                        wayland_server::WEnum::Value(served::Mode::Split) => "split",
                        wayland_server::WEnum::Unknown(_) => "unknown",
                    };
                    let mut pressed = state.pressed.lock().unwrap();
                    pressed.push(format!("present {mode_name} {blur}"));
                }
                served::Request::QuickPaste {
                    generation,
                    selection_token,
                } => {
                    state
                        .pressed
                        .lock()
                        .unwrap()
                        .push(format!("quick_paste {generation} {selection_token}"));
                }
                served::Request::PressChord { mods, key } => {
                    state
                        .pressed
                        .lock()
                        .unwrap()
                        .push(format!("chord {mods} {key}"));
                }
                served::Request::CommitText { generation, text } => {
                    state
                        .pressed
                        .lock()
                        .unwrap()
                        .push(format!("commit {generation} {text}"));
                }
                served::Request::ScrollAxis { dx_v120, dy_v120 } => {
                    state
                        .pressed
                        .lock()
                        .unwrap()
                        .push(format!("scroll {dx_v120} {dy_v120}"));
                }
                served::Request::WindowAction { action } => {
                    let name = match action {
                        wayland_server::WEnum::Value(served::WindowActionKind::TileLeft) => {
                            "tile_left"
                        }
                        wayland_server::WEnum::Value(served::WindowActionKind::TileRight) => {
                            "tile_right"
                        }
                        wayland_server::WEnum::Value(served::WindowActionKind::Maximize) => {
                            "maximize"
                        }
                        wayland_server::WEnum::Value(served::WindowActionKind::Restore) => {
                            "restore"
                        }
                        wayland_server::WEnum::Unknown(_) => "unknown",
                    };
                    state
                        .pressed
                        .lock()
                        .unwrap()
                        .push(format!("win {name}"));
                }
                served::Request::Destroy => {}
            }
        }
    }

    struct TestClient;

    impl wayland_server::backend::ClientData for TestClient {}

    /// 시험이 컴포지터에 시키는 것: 지켜보는 셸에 글 입력 소식을 보내고, 다 보냈으면 알린다
    type Announce = (TextInputEvent, mpsc::Sender<()>);

    /// 다른 스레드에서 도는 시험용 컴포지터. 클라이언트의 roundtrip이 답을 받으려면 따로 돌아야 한다
    struct Server {
        pressed: Arc<Mutex<Vec<String>>>,
        announce: mpsc::Sender<Announce>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Server {
        /// `version`이면 그 판의 화면 키보드 전역을 준다(셸에게). 아니면 앱에게처럼 주지 않는다
        fn start(stream: UnixStream, version: Option<u32>) -> Self {
            let pressed = Arc::new(Mutex::new(Vec::new()));
            let (announce, announced) = mpsc::channel::<Announce>();
            let stop = Arc::new(AtomicBool::new(false));
            let thread = {
                let pressed = pressed.clone();
                let stop = stop.clone();
                thread::spawn(move || {
                    let mut display = Display::<Compositor>::new().unwrap();
                    let mut handle = display.handle();
                    if let Some(version) = version {
                        handle.create_global::<Compositor, ServedOsk, ()>(version, ());
                    }
                    handle.insert_client(stream, Arc::new(TestClient)).unwrap();
                    let mut state = Compositor {
                        pressed,
                        ..Compositor::default()
                    };
                    while !stop.load(Ordering::Relaxed) {
                        display.dispatch_clients(&mut state).unwrap();
                        while let Ok((event, done)) = announced.try_recv() {
                            for watcher in &state.watchers {
                                match &event {
                                    TextInputEvent::Changed(active) => {
                                        watcher.text_input(u32::from(*active));
                                    }
                                    TextInputEvent::Commands(commands) => watcher.edit_commands(
                                        u32::from(commands.cut),
                                        u32::from(commands.copy),
                                        u32::from(commands.paste),
                                    ),
                                    TextInputEvent::Tapped => watcher.tapped(),
                                    TextInputEvent::Candidates(candidates) => {
                                        for text in &candidates.texts {
                                            watcher.candidate(text.clone());
                                        }
                                        watcher.candidates(
                                            candidates.serial,
                                            candidates.highlighted.map_or(-1, |index| index as i32),
                                        );
                                    }
                                    TextInputEvent::Preedit(active) => {
                                        if watcher.version() >= served::EVT_PREEDIT_SINCE {
                                            watcher.preedit(u32::from(*active));
                                        }
                                    }
                                    TextInputEvent::QuickPasteEligible {
                                        eligible,
                                        generation,
                                    } => {
                                        if watcher.version() >= served::EVT_QUICK_PASTE_ELIGIBLE_SINCE
                                        {
                                            watcher.quick_paste_eligible(
                                                u32::from(*eligible),
                                                *generation,
                                            );
                                        }
                                    }
                                    TextInputEvent::EdgePull { side, kind, y_px } => {
                                        if watcher.version() >= served::EVT_EDGE_PULL_SINCE {
                                            watcher.edge_pull(
                                                match side {
                                                    EdgeSide::Left => served::EdgeSide::Left,
                                                    EdgeSide::Right => served::EdgeSide::Right,
                                                },
                                                match kind {
                                                    EdgePullKind::ShortOsk => {
                                                        served::EdgePullKind::ShortOsk
                                                    }
                                                    EdgePullKind::LongRadial => {
                                                        served::EdgePullKind::LongRadial
                                                    }
                                                },
                                                *y_px,
                                            );
                                        }
                                    }
                                    TextInputEvent::GripHint(side) => {
                                        if watcher.version() >= served::EVT_GRIP_HINT_SINCE {
                                            watcher.grip_hint(match side {
                                                GripSide::Unknown => served::GripSide::Unknown,
                                                GripSide::Left => served::GripSide::Left,
                                                GripSide::Right => served::GripSide::Right,
                                                GripSide::Both => served::GripSide::Both,
                                            });
                                        }
                                    }
                                    TextInputEvent::InputDeviceHint { stylus } => {
                                        if watcher.version() >= served::EVT_INPUT_DEVICE_HINT_SINCE
                                        {
                                            watcher.input_device_hint(u32::from(*stylus));
                                        }
                                    }
                                    TextInputEvent::CursorRect(rect) => {
                                        if watcher.version() >= served::EVT_CURSOR_RECT_SINCE {
                                            if let Some((x, y, w, h)) = rect {
                                                watcher.cursor_rect(*x, *y, *w, *h);
                                            } else {
                                                watcher.cursor_rect(0, 0, 0, 0);
                                            }
                                        }
                                    }
                                    TextInputEvent::FocusContext {
                                        generation,
                                        app_id,
                                        is_terminal,
                                        is_secret,
                                    } => {
                                        if watcher.version() >= served::EVT_FOCUS_CONTEXT_SINCE {
                                            watcher.focus_context(
                                                *generation,
                                                app_id.clone(),
                                                u32::from(*is_terminal),
                                                u32::from(*is_secret),
                                            );
                                        }
                                    }
                                }
                            }
                            let _ = done.send(());
                        }
                        let _ = display.flush_clients();
                        thread::sleep(Duration::from_millis(1));
                    }
                })
            };
            Self {
                pressed,
                announce,
                stop,
                thread: Some(thread),
            }
        }

        /// 지켜보는 셸에 글 입력 소식을 보낸다. 보낸 뒤에 돌아온다
        fn announce(&self, event: TextInputEvent) {
            let (done, sent) = mpsc::channel();
            self.announce.send((event, done)).unwrap();
            sent.recv_timeout(Duration::from_secs(10))
                .expect("the test compositor did not announce");
        }

        fn wait_for_keys(&self, count: usize) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let pressed = self.pressed.lock().unwrap().clone();
                if pressed.len() >= count {
                    return pressed;
                }
                assert!(Instant::now() < deadline, "only got {pressed:?}");
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// 시험용 컴포지터에 붙은 연결. 이 기계에 libwayland-client가 없으면(실행 중에 연다) None이다
    fn connect(version: Option<u32>) -> Option<(Server, Connection)> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let connection = match Connection::from_socket(ours) {
            Ok(connection) => connection,
            Err(err) => {
                eprintln!("no libwayland-client ({err}); skipping the protocol test");
                return None;
            }
        };
        Some((Server::start(theirs, version), connection))
    }

    /// GTK가 소켓을 읽는 대신 시험이 읽는다: 컴포지터가 그때까지 보낸 이벤트를 받아 큐에 넣는다
    fn read_socket(keyboard: &CompositorKeyboard) {
        let inner = &keyboard.0;
        inner
            .queue
            .borrow_mut()
            .roundtrip(&mut inner.events.borrow_mut())
            .unwrap();
    }

    /// 셸·로그인 화면의 키가 컴포지터에 누른 차례로 닿고, 셸은 컴포지터가 알린 글 입력 소식을 받은 차례로 받는다
    #[test]
    fn keys_and_text_input_go_over_the_shell_protocol() {
        let Some((server, connection)) = connect(Some(VERSION)) else {
            return;
        };
        let keyboard = CompositorKeyboard::bind(connection).expect("the shell sees the global");
        for output in [
            Output::Char('a'),
            Output::Char('B'),
            Output::Char(' '),
            Output::Delete,
            Output::Return,
            Output::Command(Command::Copy),
        ] {
            keyboard.send(output);
        }
        assert_eq!(
            server.wait_for_keys(6),
            ["a", "B", " ", "BackSpace", "Return", "Copy"]
        );

        use TextInputEvent::{Changed, Commands as Offered, Tapped};
        // 지켜보기 전에는 글 입력 소식을 받지 않는다 (로그인 화면은 지켜보지 않는다)
        server.announce(Changed(true));
        read_socket(&keyboard);
        assert!(keyboard.take_text_input().is_empty());
        // 지켜보면 지금 상태가 바로 오고, 그 뒤로 바뀐 것과 눌린 칸이 차례로 온다
        keyboard.watch_text_input();
        read_socket(&keyboard);
        let password = Commands {
            cut: false,
            copy: false,
            paste: true,
        };
        server.announce(Changed(true));
        server.announce(Offered(password));
        server.announce(Tapped);
        server.announce(Changed(false));
        server.announce(Changed(true));
        read_socket(&keyboard);
        assert_eq!(
            keyboard.take_text_input(),
            [
                Changed(false),
                Changed(true),
                Offered(password),
                Tapped,
                Changed(false),
                Changed(true)
            ]
        );
        assert!(keyboard.take_text_input().is_empty());
    }

    /// 후보는 한 벌씩 온다. 고른 것은 번호와 차례로 돌아간다
    #[test]
    fn candidates_come_in_whole_sets() {
        let Some((server, connection)) = connect(Some(VERSION)) else {
            return;
        };
        let keyboard = CompositorKeyboard::bind(connection).expect("the shell sees the global");
        keyboard.watch_text_input();
        keyboard.show_candidates(true);
        read_socket(&keyboard);
        keyboard.take_text_input();
        let first = Candidates {
            serial: 3,
            texts: vec!["你好".into(), "你".into()],
            highlighted: Some(0),
        };
        let none = Candidates {
            serial: 4,
            ..Candidates::default()
        };
        server.announce(TextInputEvent::Candidates(first.clone()));
        server.announce(TextInputEvent::Candidates(none.clone()));
        read_socket(&keyboard);
        assert_eq!(
            keyboard.take_text_input(),
            [
                TextInputEvent::Candidates(first),
                TextInputEvent::Candidates(none)
            ]
        );
        keyboard.select_candidate(3, 1);
        keyboard.show_candidates(false);
        assert_eq!(server.wait_for_keys(3), ["show 1", "select 3 1", "show 0"]);
    }

    /// 옛 컴포지터(판 1)에는 후보의 요청을 보내지 않는다. 보내면 프로토콜 오류로 셸이 끝난다
    #[test]
    fn an_older_compositor_gets_no_candidate_requests() {
        let Some((server, connection)) = connect(Some(1)) else {
            return;
        };
        let keyboard = CompositorKeyboard::bind(connection).expect("the shell sees the global");
        keyboard.show_candidates(true);
        keyboard.select_candidate(1, 0);
        keyboard.send(Output::Char('a'));
        read_socket(&keyboard);
        assert_eq!(server.wait_for_keys(1), ["a"]);
    }

    /// 컴포지터가 전역을 주지 않으면(앱, 다른 컴포지터) 쓰지 못한다. 로그인 화면은 그때 제 칸에 바로 넣는다
    #[test]
    fn without_the_global_there_is_no_compositor_keyboard() {
        let Some((_server, connection)) = connect(None) else {
            return;
        };
        assert!(CompositorKeyboard::bind(connection).is_none());
    }

    #[test]
    fn presentation_mode_and_blur_go_over_v3() {
        let Some((server, connection)) = connect(Some(VERSION)) else {
            return;
        };
        let keyboard = CompositorKeyboard::bind(connection).expect("the shell sees the global");
        assert!(keyboard.supports_presentation());
        keyboard.watch_text_input();
        keyboard.set_presentation(OskMode::Floating, false);
        keyboard.set_presentation(OskMode::Split, false);
        keyboard.set_presentation(OskMode::Docked, true);
        keyboard.quick_paste(7, 42);
        server.announce(TextInputEvent::Preedit(true));
        server.announce(TextInputEvent::QuickPasteEligible {
            eligible: true,
            generation: 7,
        });
        read_socket(&keyboard);
        assert_eq!(
            server.wait_for_keys(4),
            [
                "present floating 0",
                "present split 0",
                "present docked 1",
                "quick_paste 7 42"
            ]
        );
        let evs = keyboard.take_text_input();
        assert!(evs.contains(&TextInputEvent::Preedit(true)));
        assert!(evs.contains(&TextInputEvent::QuickPasteEligible {
            eligible: true,
            generation: 7,
        }));
    }

    #[test]
    fn a_v2_compositor_gets_no_presentation_requests() {
        let Some((server, connection)) = connect(Some(2)) else {
            return;
        };
        let keyboard = CompositorKeyboard::bind(connection).expect("the shell sees the global");
        assert!(!keyboard.supports_presentation());
        keyboard.set_presentation(OskMode::Floating, false);
        keyboard.quick_paste(7, 42);
        keyboard.send(Output::Char('a'));
        read_socket(&keyboard);
        assert_eq!(server.wait_for_keys(1), ["a"]);
    }

    #[test]
    fn v4_requests_and_events_round_trip() {
        let Some((server, connection)) = connect(Some(4)) else {
            return;
        };
        let keyboard = CompositorKeyboard::bind(connection).expect("the shell sees the global");
        assert!(keyboard.supports_v4());
        keyboard.watch_text_input();
        keyboard.press_chord(ChordModifiers::CTRL.union(ChordModifiers::SHIFT), "p");
        keyboard.commit_text(11, "git status");
        keyboard.scroll_axis(0, 120);
        keyboard.window_action(WindowAction::TileLeft);
        server.announce(TextInputEvent::EdgePull {
            side: EdgeSide::Right,
            kind: EdgePullKind::ShortOsk,
            y_px: 640,
        });
        server.announce(TextInputEvent::GripHint(GripSide::Right));
        server.announce(TextInputEvent::InputDeviceHint { stylus: true });
        server.announce(TextInputEvent::CursorRect(Some((120, 400, 2, 24))));
        server.announce(TextInputEvent::FocusContext {
            generation: 11,
            app_id: "code".to_string(),
            is_terminal: false,
            is_secret: false,
        });
        read_socket(&keyboard);
        assert_eq!(
            server.wait_for_keys(4),
            ["chord 3 p", "commit 11 git status", "scroll 0 120", "win tile_left"]
        );
        let evs = keyboard.take_text_input();
        assert!(evs.contains(&TextInputEvent::EdgePull {
            side: EdgeSide::Right,
            kind: EdgePullKind::ShortOsk,
            y_px: 640,
        }));
        assert!(evs.contains(&TextInputEvent::GripHint(GripSide::Right)));
        assert!(evs.contains(&TextInputEvent::InputDeviceHint { stylus: true }));
        assert!(evs.contains(&TextInputEvent::CursorRect(Some((120, 400, 2, 24)))));
        assert!(evs.contains(&TextInputEvent::FocusContext {
            generation: 11,
            app_id: "code".to_string(),
            is_terminal: false,
            is_secret: false,
        }));
    }

    #[test]
    fn a_v3_compositor_gets_no_v4_requests() {
        let Some((server, connection)) = connect(Some(3)) else {
            return;
        };
        let keyboard = CompositorKeyboard::bind(connection).expect("the shell sees the global");
        assert!(keyboard.supports_presentation());
        assert!(!keyboard.supports_v4());
        keyboard.press_chord(ChordModifiers::CTRL, "s");
        keyboard.commit_text(1, "hello");
        keyboard.scroll_axis(0, 120);
        keyboard.window_action(WindowAction::Maximize);
        keyboard.send(Output::Char('z'));
        read_socket(&keyboard);
        assert_eq!(server.wait_for_keys(1), ["z"]);
    }
}

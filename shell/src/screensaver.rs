// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 세션 버스의 org.freedesktop.ScreenSaver. 앱이 요청한 동안만 Wayland의 idle-inhibit을
//! 잡는다. 사용자의 깨어 있기 설정(다음 로그인과 전원 키에도 영향)은 바꾸지 않는다.

use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use gdk4_wayland::prelude::*;
use gtk4::{self as gtk, gio, glib, prelude::*};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_registry, wl_surface::WlSurface},
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1 as Manager,
    zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1 as Inhibitor,
};

const NAME: &str = "org.freedesktop.ScreenSaver";
const PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];
const COMPOSITOR: &str = "org.buntos.Compositor";
const COMPOSITOR_PATH: &str = "/org/buntos/Compositor";
const COMPOSITOR_INTERFACE: &str = "org.buntos.Compositor1";
const XML: &str = r#"<node><interface name="org.freedesktop.ScreenSaver">
    <method name="Inhibit">
        <arg type="s" direction="in" name="application_name"/>
        <arg type="s" direction="in" name="reason_for_inhibit"/>
        <arg type="u" direction="out" name="cookie"/>
    </method>
    <method name="UnInhibit"><arg type="u" direction="in" name="cookie"/></method>
    <method name="Lock"/>
    <method name="GetActive"><arg type="b" direction="out" name="active"/></method>
    <signal name="ActiveChanged"><arg type="b" name="active"/></signal>
</interface></node>"#;

pub fn start(app: &gtk::Application, menubar: &gtk::ApplicationWindow) {
    let service = Rc::new(RefCell::new(None));
    let (acquired, lost) = (service.clone(), service.clone());
    let window = menubar.downgrade();
    let owner = Rc::new(RefCell::new(None));
    let failed = owner.clone();
    let id = gio::bus_own_name(
        gio::BusType::Session,
        NAME,
        gio::BusNameOwnerFlags::DO_NOT_QUEUE,
        |_, _| {},
        move |bus, _| {
            let window = window.clone();
            let idle = OnceCell::new();
            let acquire = move || {
                let surface = window
                    .upgrade()?
                    .surface()?
                    .downcast::<gdk4_wayland::WaylandSurface>()
                    .ok()?;
                let surface = surface.wl_surface()?;
                let idle = idle.get_or_init(|| Idle::connect(&surface)).as_ref()?;
                idle.borrow_mut().inhibit(&surface)
            };
            match Service::export(&bus, acquire) {
                Ok(server) => {
                    acquired.replace(Some(server));
                }
                Err(error) => {
                    eprintln!("bunt-shell: {NAME}: {error}");
                    if let Some(id) = failed.take() {
                        gio::bus_unown_name(id);
                    }
                }
            }
        },
        move |_, name| {
            lost.take();
            eprintln!("bunt-shell: could not own {name}");
        },
    );
    owner.replace(Some(id));
    app.connect_shutdown(move |_| {
        service.take();
        if let Some(id) = owner.take() {
            gio::bus_unown_name(id);
        }
    });
}

// comp/src/idle.rs는 같은 표면의 억제 요청을 한꺼번에 푼다. 모든 쿠키가 하나를 나눠 쓴다.
struct Requests<T> {
    next: u32,
    owners: HashMap<u32, String>,
    inhibitor: Option<T>,
}

impl<T> Requests<T> {
    fn add(&mut self, owner: &str, acquire: &impl Fn() -> Option<T>) -> Option<u32> {
        if self.inhibitor.is_none() {
            self.inhibitor = Some(acquire()?);
        }
        loop {
            self.next = self.next.wrapping_add(1).max(1);
            if !self.owners.contains_key(&self.next) {
                self.owners.insert(self.next, owner.to_owned());
                return Some(self.next);
            }
        }
    }

    fn remove(&mut self, owner: &str, cookie: Option<u32>) -> bool {
        let before = self.owners.len();
        self.owners
            .retain(|id, client| client != owner || cookie.is_some_and(|c| c != *id));
        if self.owners.is_empty() {
            self.inhibitor = None;
        }
        self.owners.len() != before
    }
}

struct Service<T> {
    requests: Rc<RefCell<Requests<T>>>,
    bus: gio::DBusConnection,
    objects: Vec<gio::RegistrationId>,
    signals: Vec<gio::SignalSubscription>,
}

impl<T> Drop for Service<T> {
    fn drop(&mut self) {
        for object in self.objects.drain(..) {
            let _ = self.bus.unregister_object(object);
        }
    }
}

impl<T: 'static> Service<T> {
    fn export(
        bus: &gio::DBusConnection,
        acquire: impl Fn() -> Option<T> + 'static,
    ) -> Result<Self, glib::Error> {
        let interface = gio::DBusNodeInfo::for_xml(XML)?
            .lookup_interface(NAME)
            .expect("ScreenSaver interface");
        let requests = Rc::new(RefCell::new(Requests {
            next: 0,
            owners: HashMap::new(),
            inhibitor: None,
        }));
        let mut service = Self {
            requests,
            bus: bus.clone(),
            objects: vec![],
            signals: vec![],
        };
        let pending = Rc::downgrade(&service.requests);
        service.signals.push(bus.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if let Some((name, old, new)) = signal.parameters.get::<(String, String, String)>()
                    && name == old
                    && new.is_empty()
                    && let Some(pending) = pending.upgrade()
                {
                    pending.borrow_mut().remove(&name, None);
                }
            },
        ));
        service.signals.push(bus.subscribe_to_signal(
            Some(COMPOSITOR),
            Some(COMPOSITOR_INTERFACE),
            Some("LockedChanged"),
            Some(COMPOSITOR_PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if signal.parameters.get::<(bool,)>().is_some() {
                    for path in PATHS {
                        let _ = signal.connection.emit_signal(
                            None,
                            path,
                            NAME,
                            "ActiveChanged",
                            Some(signal.parameters),
                        );
                    }
                }
            },
        ));
        let acquire = Rc::new(acquire);
        for path in PATHS {
            let requests = Rc::downgrade(&service.requests);
            let acquire = acquire.clone();
            let object = bus
                .register_object(path, &interface)
                .method_call(move |bus, sender, _, _, method, params, invocation| {
                    let (Some(sender), Some(requests)) = (sender, requests.upgrade()) else {
                        return invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.AccessDenied",
                            "missing sender",
                        );
                    };
                    match method {
                        "Inhibit" => {
                            if let Some(cookie) =
                                requests.borrow_mut().add(sender, acquire.as_ref())
                            {
                                invocation.return_value(Some(&(cookie,).to_variant()));
                            } else {
                                invocation.return_dbus_error(
                                    "org.freedesktop.DBus.Error.NotSupported",
                                    "Wayland idle inhibition unavailable",
                                );
                            }
                        }
                        "UnInhibit" => {
                            let cookie = params.child_get::<u32>(0);
                            if requests.borrow_mut().remove(sender, Some(cookie)) {
                                invocation.return_value(None);
                            } else {
                                invocation.return_dbus_error(
                                    "org.freedesktop.DBus.Error.InvalidArgs",
                                    "unknown cookie for this sender",
                                );
                            }
                        }
                        "Lock" | "GetActive" => {
                            let method = if method == "Lock" {
                                "Lock"
                            } else {
                                "GetLocked"
                            };
                            bus.call(
                                Some(COMPOSITOR),
                                COMPOSITOR_PATH,
                                COMPOSITOR_INTERFACE,
                                method,
                                None,
                                None,
                                gio::DBusCallFlags::NO_AUTO_START,
                                2000,
                                gio::Cancellable::NONE,
                                move |result| match result {
                                    Ok(reply) => invocation.return_value(Some(&reply)),
                                    Err(error) => invocation.return_dbus_error(
                                        "org.freedesktop.DBus.Error.Failed",
                                        &error.to_string(),
                                    ),
                                },
                            );
                        }
                        _ => invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.UnknownMethod",
                            "unknown method",
                        ),
                    }
                })
                .build()?;
            service.objects.push(object);
        }
        Ok(service)
    }
}

struct Idle {
    queue: EventQueue<Registry>,
    registry: Registry,
}

#[derive(Default)]
struct Registry(Option<(u32, Manager)>);

impl Dispatch<wl_registry::WlRegistry, ()> for Registry {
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
                name, interface, ..
            } if interface == Manager::interface().name => {
                state.0 = Some((name, registry.bind(name, 1, qh, ())));
            }
            wl_registry::Event::GlobalRemove { name }
                if state.0.as_ref().is_some_and(|(id, _)| name == *id) =>
            {
                state.0 = None;
            }
            _ => {}
        }
    }
}
delegate_noop!(Registry: Manager);
delegate_noop!(Registry: Inhibitor);

impl Idle {
    fn connect(surface: &WlSurface) -> Option<RefCell<Self>> {
        let connection = Connection::from_backend(surface.backend().upgrade()?);
        let mut queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut registry = Registry::default();
        queue.roundtrip(&mut registry).ok()?;
        Some(RefCell::new(Self { queue, registry }))
    }

    fn inhibit(&mut self, surface: &WlSurface) -> Option<Guard> {
        self.queue.dispatch_pending(&mut self.registry).ok()?;
        let (_, manager) = self.registry.0.as_ref()?;
        let guard = Guard(manager.create_inhibitor(surface, &self.queue.handle(), ()));
        self.queue.flush().ok()?;
        guard.0.is_alive().then_some(guard)
    }
}

struct Guard(Inhibitor);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.destroy();
        if let Some(backend) = self.0.backend().upgrade() {
            let _ = backend.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, time::Duration};

    async fn connect(address: &str) -> gio::DBusConnection {
        gio::DBusConnection::for_address_future(
            address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
        )
        .await
        .unwrap()
    }

    async fn own(bus: &gio::DBusConnection, name: &str) {
        let reply = bus
            .call_future(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                Some(&(name, 4u32).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                2000,
            )
            .await
            .unwrap();
        assert_eq!(reply.get::<(u32,)>(), Some((1,)));
    }

    async fn call(
        client: &gio::DBusConnection,
        path: &str,
        method: &str,
        args: glib::Variant,
    ) -> Result<glib::Variant, glib::Error> {
        client
            .call_future(
                Some(NAME),
                path,
                NAME,
                method,
                Some(&args),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                2000,
            )
            .await
    }

    #[test]
    fn callers_share_the_inhibitor_until_the_last_release_or_disconnect() {
        let Some((_serial, bus)) = crate::service_dialog::test_bus() else {
            return;
        };
        let address = bus.bus_address().unwrap();
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let server = connect(&address).await;
                    let a = connect(&address).await;
                    let b = connect(&address).await;
                    own(&server, NAME).await;

                    let enabled = Rc::new(Cell::new(false));
                    let token = Rc::new(());
                    let (available, lease) = (enabled.clone(), Rc::downgrade(&token));
                    let service = Service::export(&server, move || {
                        available.get().then(|| lease.upgrade().unwrap())
                    })
                    .unwrap();
                    let args = ("movie", "playback").to_variant();
                    let error = call(&a, PATHS[0], "Inhibit", args.clone())
                        .await
                        .unwrap_err();
                    assert_eq!(
                        gio::DBusError::remote_error(&error).as_deref(),
                        Some("org.freedesktop.DBus.Error.NotSupported")
                    );
                    enabled.set(true);
                    let first = call(&a, PATHS[0], "Inhibit", args.clone()).await.unwrap();
                    let second = call(&b, PATHS[1], "Inhibit", args.clone()).await.unwrap();
                    assert_ne!(first, second);
                    assert_ne!(first.child_get::<u32>(0), 0);
                    assert_eq!(Rc::strong_count(&token), 2);
                    assert!(
                        call(&b, PATHS[1], "UnInhibit", first.clone())
                            .await
                            .is_err()
                    );
                    call(&a, PATHS[1], "UnInhibit", first.clone())
                        .await
                        .unwrap();
                    assert!(call(&a, PATHS[0], "UnInhibit", first).await.is_err());
                    assert_eq!(Rc::strong_count(&token), 2);
                    b.close_future().await.unwrap();
                    for _ in 0..100 {
                        if Rc::strong_count(&token) == 1 {
                            break;
                        }
                        glib::timeout_future(Duration::from_millis(5)).await;
                    }
                    assert_eq!(Rc::strong_count(&token), 1);
                    let last = call(&a, PATHS[0], "Inhibit", args.clone()).await.unwrap();
                    call(&a, PATHS[1], "UnInhibit", last).await.unwrap();
                    assert_eq!(Rc::strong_count(&token), 1);
                    call(&a, PATHS[0], "Inhibit", args).await.unwrap();
                    drop(service);
                    assert_eq!(Rc::strong_count(&token), 1);
                })
            })
            .unwrap();
        bus.down();
    }

    fn register_locker(compositor: &gio::DBusConnection) -> gio::RegistrationId {
        let interface = gio::DBusNodeInfo::for_xml(r#"<node><interface name="org.buntos.Compositor1">
                <method name="Lock"/><method name="GetLocked"><arg type="b" direction="out"/></method>
            </interface></node>"#).unwrap().lookup_interface(COMPOSITOR_INTERFACE).unwrap();
        let locked = Cell::new(false);
        compositor
            .register_object(COMPOSITOR_PATH, &interface)
            .method_call(move |bus, _, _, _, method, _, invocation| {
                if method == "Lock" {
                    locked.set(true);
                    bus.emit_signal(
                        None,
                        COMPOSITOR_PATH,
                        COMPOSITOR_INTERFACE,
                        "LockedChanged",
                        Some(&(true,).to_variant()),
                    )
                    .unwrap();
                    invocation.return_value(None);
                } else {
                    invocation.return_value(Some(&(locked.get(),).to_variant()));
                }
            })
            .build()
            .unwrap()
    }

    #[test]
    fn lock_state_and_changes_come_from_the_compositor() {
        let Some((_serial, bus)) = crate::service_dialog::test_bus() else {
            return;
        };
        let address = bus.bus_address().unwrap();
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                context.block_on(async {
                    let server = connect(&address).await;
                    let client = connect(&address).await;
                    let compositor = connect(&address).await;
                    own(&server, NAME).await;
                    let _service = Service::export(&server, || None::<()>).unwrap();
                    assert!(
                        call(&client, PATHS[0], "Lock", ().to_variant())
                            .await
                            .is_err()
                    );
                    let _object = register_locker(&compositor);
                    own(&compositor, COMPOSITOR).await;
                    let changed = Rc::new(Cell::new(None));
                    let seen = changed.clone();
                    let _signal = client.subscribe_to_signal(
                        Some(NAME),
                        Some(NAME),
                        Some("ActiveChanged"),
                        Some(PATHS[0]),
                        None,
                        gio::DBusSignalFlags::NONE,
                        move |signal| seen.set(signal.parameters.get::<(bool,)>()),
                    );
                    let get = || call(&client, PATHS[1], "GetActive", ().to_variant());
                    assert_eq!(get().await.unwrap().get::<(bool,)>(), Some((false,)));
                    call(&client, PATHS[0], "Lock", ().to_variant())
                        .await
                        .unwrap();
                    assert_eq!(get().await.unwrap().get::<(bool,)>(), Some((true,)));
                    assert_eq!(changed.get(), Some((true,)));
                })
            })
            .unwrap();
        bus.down();
    }
}

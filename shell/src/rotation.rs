// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 내장(또는 주) 디스플레이의 가로·세로 방향 전환. 가속도계 IIO 노드가 없는 태블릿(TB375FC)에서도 제어 센터에서
//! 한 번 눌러 가로(0°)와 세로(90°)를 바꾼다. 컴포지터(org.buntos.Compositor1)의 GetOutputs와
//! SetOutputRotation을 쓰고, OutputsChanged 신호를 따라간다.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gtk4::{gio, glib, prelude::*};

use crate::extras::Listeners;

const COMPOSITOR_NAME: &str = "org.buntos.Compositor";
const COMPOSITOR_PATH: &str = "/org/buntos/Compositor";
const COMPOSITOR_INTERFACE: &str = "org.buntos.Compositor1";

#[derive(Clone, Debug, PartialEq, Eq)]
struct TargetOutput {
    name: String,
    degrees: u32,
}

impl TargetOutput {
    fn is_portrait(&self) -> bool {
        is_portrait_degrees(self.degrees)
    }
}

pub const fn is_portrait_degrees(degrees: u32) -> bool {
    matches!(degrees, 90 | 270)
}

/// 회전할 대상 화면을 고른다: 내장 화면(builtin)이 먼저이고, 없으면 주 화면(primary), 그것도 없으면 첫 화면이다.
/// 회전 값을 알리지 않는 예전 컴포지터면 None이다
fn choose_output(entries: &[(String, bool, bool, Option<u32>)]) -> Option<TargetOutput> {
    let pick = entries
        .iter()
        .find(|(_, builtin, _, rot)| *builtin && rot.is_some())
        .or_else(|| {
            entries
                .iter()
                .find(|(_, _, primary, rot)| *primary && rot.is_some())
        })
        .or_else(|| entries.iter().find(|(_, _, _, rot)| rot.is_some()))?;
    Some(TargetOutput {
        name: pick.0.clone(),
        degrees: pick.3?,
    })
}

struct Inner {
    proxy: RefCell<Option<gio::DBusProxy>>,
    target: RefCell<Option<TargetOutput>>,
    refresh_gen: Cell<u64>,
    subscription: RefCell<Option<gio::SignalSubscription>>,
    listeners: Listeners<Rotation>,
}

#[derive(Clone)]
pub struct Rotation(Rc<Inner>);

impl Rotation {
    pub fn start() -> Self {
        let rotation = Self(Rc::new(Inner {
            proxy: RefCell::default(),
            target: RefCell::default(),
            refresh_gen: Cell::new(0),
            subscription: RefCell::default(),
            listeners: RefCell::default(),
        }));
        rotation.connect();
        rotation
    }

    pub fn available(&self) -> bool {
        self.0.target.borrow().is_some()
    }

    pub fn is_portrait(&self) -> bool {
        self.0
            .target
            .borrow()
            .as_ref()
            .is_some_and(TargetOutput::is_portrait)
    }

    pub fn set_portrait(&self, portrait: bool) {
        let Some(proxy) = self.0.proxy.borrow().clone() else {
            self.notify();
            return;
        };
        let degrees: u32 = if portrait { 90 } else { 0 };
        let name = {
            let mut target = self.0.target.borrow_mut();
            let Some(current) = target.as_mut() else {
                drop(target);
                self.notify();
                return;
            };
            current.degrees = degrees;
            current.name.clone()
        };
        self.notify();
        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            let args = (name.as_str(), degrees).to_variant();
            if let Err(err) = proxy
                .call_future(
                    "SetOutputRotation",
                    Some(&args),
                    gio::DBusCallFlags::NONE,
                    2000,
                )
                .await
            {
                eprintln!("bunt-shell: SetOutputRotation({name}, {degrees}): {err}");
                if let Some(inner) = weak.upgrade() {
                    Rotation(inner).refresh();
                }
            }
        });
    }

    pub fn subscribe(&self, listener: impl Fn(&Rotation) + 'static) {
        self.0.listeners.borrow_mut().push(Box::new(listener));
    }

    fn notify(&self) {
        for listener in self.0.listeners.borrow().iter() {
            listener(self);
        }
    }

    fn connect(&self) {
        let target = self.clone();
        gio::DBusProxy::for_bus(
            gio::BusType::Session,
            gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES,
            None,
            COMPOSITOR_NAME,
            COMPOSITOR_PATH,
            COMPOSITOR_INTERFACE,
            gio::Cancellable::NONE,
            move |result| {
                let proxy = match result {
                    Ok(proxy) => proxy,
                    Err(err) => {
                        eprintln!("bunt-shell: {COMPOSITOR_NAME}: {err}");
                        return;
                    }
                };
                let on_signal = target.clone();
                let subscription = proxy.connection().subscribe_to_signal(
                    Some(COMPOSITOR_NAME),
                    Some(COMPOSITOR_INTERFACE),
                    Some("OutputsChanged"),
                    Some(COMPOSITOR_PATH),
                    None,
                    gio::DBusSignalFlags::NONE,
                    move |_| on_signal.refresh(),
                );
                target.0.subscription.replace(Some(subscription));
                let on_owner = target.clone();
                proxy.connect_notify_local(Some("g-name-owner"), move |_, _| {
                    on_owner.refresh();
                });
                target.0.proxy.replace(Some(proxy));
                target.refresh();
            },
        );
    }

    fn refresh(&self) {
        let Some(proxy) = self.0.proxy.borrow().clone() else {
            return;
        };
        let generation = self.0.refresh_gen.get().wrapping_add(1);
        self.0.refresh_gen.set(generation);
        let weak = Rc::downgrade(&self.0);
        glib::spawn_future_local(async move {
            let reply = proxy
                .call_future("GetOutputs", None, gio::DBusCallFlags::NONE, 2000)
                .await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.refresh_gen.get() != generation {
                return;
            }
            let parsed = reply.ok().and_then(|reply| {
                let entries: Vec<(String, bool, bool, Option<u32>)> = reply
                    .child_value(0)
                    .iter()
                    .filter_map(|output| {
                        let dict = glib::VariantDict::new(Some(&output));
                        let name = dict.lookup::<String>("name").ok().flatten()?;
                        let builtin = dict.lookup::<bool>("builtin").ok().flatten().unwrap_or(false);
                        let primary = dict.lookup::<bool>("primary").ok().flatten().unwrap_or(false);
                        let rotation = dict.lookup::<u32>("rotation").ok().flatten();
                        Some((name, builtin, primary, rotation))
                    })
                    .collect();
                choose_output(&entries)
            });
            let changed = *inner.target.borrow() != parsed;
            inner.target.replace(parsed);
            if changed {
                Rotation(inner).notify();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_builtin_then_primary_and_detects_portrait_angles() {
        let outputs = [
            ("HDMI-A-1".into(), false, true, Some(0)),
            ("DSI-1".into(), true, false, Some(90)),
        ];
        let chosen = choose_output(&outputs).unwrap();
        assert_eq!(chosen.name, "DSI-1");
        assert!(chosen.is_portrait());

        let external_only = [("DP-1".into(), false, true, Some(180))];
        let chosen = choose_output(&external_only).unwrap();
        assert_eq!(chosen.name, "DP-1");
        assert!(!chosen.is_portrait());

        assert!(!is_portrait_degrees(0));
        assert!(is_portrait_degrees(90));
        assert!(!is_portrait_degrees(180));
        assert!(is_portrait_degrees(270));
        assert_eq!(choose_output(&[("DSI-1".into(), true, true, None)]), None);
    }
}

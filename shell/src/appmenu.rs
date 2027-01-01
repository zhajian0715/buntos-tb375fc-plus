// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 메뉴바의 앱 메뉴: 앞에 있는 앱의 이름과 파일·창·도움말 메뉴.
//! GNOME 앱 같은 GApplication은 창 안의 메뉴를 밖으로 내보내지 않지만, 동작(정보, 설정, 새 창,
//! 종료, 도움말)은 D-Bus로 내보낸다. 그 동작으로 메뉴를 만들고, 창 조작은 창 목록 프로토콜로 한다.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use bunt_i18n::{FluentArgs, Translations};
use gtk4::{self as gtk, gio, glib, prelude::*};

use crate::toplevels::{Toplevel, Toplevels};

/// 메뉴 모델이 앱의 원격 동작과 셸의 창 동작을 가리킬 때 쓰는 이름 앞부분
const APP_ACTIONS: &str = "focused";
const WINDOW_ACTIONS: &str = "toplevel";

struct AppMenuState {
    tr: Rc<Translations>,
    toplevels: Toplevels,
    menubar: gtk::PopoverMenuBar,
    app_id: RefCell<Option<String>>,
    remote: RefCell<Option<gio::DBusActionGroup>>,
    /// 지금 메뉴를 만든 창의 (앱 ID, 전체 화면). 창 제목처럼 메뉴에 없는 것만 바뀌면 다시 만들지
    /// 않는다. 메뉴 막대를 다시 만드는 일은 느려서 자동 가리기 같은 다른 처리를 늦춘다
    built: RefCell<Option<Visible>>,
    model: gio::Menu,
    pending: Cell<bool>,
    watched: RefCell<Vec<glib::WeakRef<gtk::PopoverMenu>>>,
}

pub fn build(tr: &Rc<Translations>, toplevels: &Toplevels) -> gtk::PopoverMenuBar {
    let model = gio::Menu::new();
    let menubar = gtk::PopoverMenuBar::from_model(Some(&model));
    menubar.add_css_class("app-menus");
    menubar.insert_action_group(WINDOW_ACTIONS, Some(&window_actions(toplevels)));

    let state = Rc::new(AppMenuState {
        tr: tr.clone(),
        toplevels: toplevels.clone(),
        menubar: menubar.clone(),
        app_id: RefCell::new(None),
        remote: RefCell::new(None),
        built: RefCell::new(None),
        model,
        pending: Cell::new(false),
        watched: RefCell::default(),
    });
    toplevels.subscribe(move |toplevels| update(&state, toplevels.active()));
    menubar
}

/// 앞에 있는 창을 다루는 동작
fn window_actions(toplevels: &Toplevels) -> gio::SimpleActionGroup {
    let group = gio::SimpleActionGroup::new();
    let add = |name: &str, run: fn(&Toplevels, &Toplevel)| {
        let action = gio::SimpleAction::new(name, None);
        let toplevels = toplevels.clone();
        action.connect_activate(move |_, _| {
            if let Some(active) = toplevels.active() {
                run(&toplevels, &active);
            }
        });
        group.add_action(&action);
    };
    add("close", |toplevels, active| toplevels.close(active));
    add("quit-app", |toplevels, active| {
        toplevels.close_app(&active.app_id)
    });
    add("zoom", |toplevels, active| {
        toplevels.set_maximized(active, !active.maximized)
    });
    add("tile-left", |_, _| request_tile("left"));
    add("tile-right", |_, _| request_tile("right"));
    add("fullscreen", |toplevels, active| {
        toplevels.set_fullscreen(active, !active.fullscreen)
    });
    group
}

fn request_tile(side: &'static str) {
    gio::bus_get(
        gio::BusType::Session,
        gio::Cancellable::NONE,
        move |result| {
            let Ok(connection) = result else {
                return;
            };
            connection.call(
                Some("org.buntos.Compositor"),
                "/org/buntos/Compositor",
                "org.buntos.Compositor1",
                "TileActiveWindow",
                Some(&(side,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                2000,
                gio::Cancellable::NONE,
                move |result| {
                    if let Err(err) = result {
                        eprintln!("bunt-shell: TileActiveWindow({side}): {err}");
                    }
                },
            );
        },
    );
}

// Only these five exported actions affect the structure of the menu.
// GTK observes enabled/disabled changes through the action group itself.
const RELEVANT: [&str; 5] = ["about", "preferences", "quit", "new-window", "help"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Visible {
    app_id: String,
    fullscreen: bool,
    actions: [bool; 5],
}

fn queue_actions(state: &Rc<AppMenuState>, remote: &gio::DBusActionGroup, name: &str) {
    if !RELEVANT.contains(&name)
        || state.remote.borrow().as_ref() != Some(remote)
        || state.pending.replace(true)
    {
        return;
    }
    let weak = Rc::downgrade(state);
    glib::idle_add_local_once(move || {
        if let Some(state) = weak.upgrade() {
            state.pending.set(false);
            // A focus change can overtake a batch of remote action signals.
            // Read the current pair, never a window or action list from the callback.
            update(&state, state.toplevels.active());
        }
    });
}

fn update(state: &Rc<AppMenuState>, active: Option<Toplevel>) {
    let app_id = active.as_ref().map(|a| a.app_id.clone());
    if *state.app_id.borrow() != app_id {
        let remote = app_id.as_deref().and_then(remote_actions);
        *state.app_id.borrow_mut() = app_id;
        *state.remote.borrow_mut() = remote.clone();
        state
            .menubar
            .insert_action_group(APP_ACTIONS, remote.as_ref());
        if let Some(remote) = remote {
            let weak = Rc::downgrade(state);
            let added = weak.clone();
            remote.connect_action_added(None, move |group, name| {
                if let Some(state) = added.upgrade() {
                    queue_actions(&state, group, name);
                }
            });
            remote.connect_action_removed(None, move |group, name| {
                if let Some(state) = weak.upgrade() {
                    queue_actions(&state, group, name);
                }
            });
            remote.list_actions();
        }
    }
    let value = active.map(|a| Visible {
        app_id: a.app_id,
        fullscreen: a.fullscreen,
        actions: RELEVANT.map(|name| {
            state
                .remote
                .borrow()
                .as_ref()
                .is_some_and(|r| r.has_action(name))
        }),
    });
    if value == *state.built.borrow() {
        return;
    }
    let old = state.built.replace(value.clone());
    if let Some(next) = value {
        let menu = menu_model(&state.tr, &next, &app_name(&next.app_id));
        reconcile(&state.model, old.as_ref(), &next, &menu);
        crate::menu_names::follow_bar(&state.menubar, &mut state.watched.borrow_mut());
    } else {
        state.model.remove_all();
        state.watched.borrow_mut().clear();
    }
}

// The bar is bound once. Reuse the File and Window popovers across focus
// changes, including their accessibility hooks and keyboard navigation.
fn reconcile(model: &gio::Menu, old: Option<&Visible>, next: &Visible, menu: &gio::Menu) {
    let changed = match old {
        None => [true; 4],
        Some(prev) => [
            prev.app_id != next.app_id || prev.actions[..3] != next.actions[..3],
            prev.actions[3] != next.actions[3],
            prev.fullscreen != next.fullscreen,
            prev.actions[4] != next.actions[4] || (prev.app_id != next.app_id && next.actions[4]),
        ],
    };
    for (i, replace) in changed.into_iter().enumerate() {
        let index = i as i32;
        if !replace {
            continue;
        }
        if model.n_items() > index {
            model.remove(index);
        }
        if menu.n_items() > index {
            model.insert_item(index, &gio::MenuItem::from_model(menu, index));
        }
    }
}

/// GApplication은 앱 ID를 버스 이름으로 쓰고, 동작을 앱 ID에서 만든 경로에 내보낸다
fn remote_actions(app_id: &str) -> Option<gio::DBusActionGroup> {
    if !gio::Application::id_is_valid(app_id) {
        return None;
    }
    let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
    Some(gio::DBusActionGroup::get(
        &connection,
        Some(app_id),
        &object_path(app_id),
    ))
}

/// g_application_get_dbus_object_path와 같은 변환: 점은 /로, -는 _로
fn object_path(app_id: &str) -> String {
    format!("/{}", app_id.replace('.', "/").replace('-', "_"))
}

/// .desktop 파일의 (지역화된) 이름. 없으면 앱 ID를 쓴다
pub fn app_name(app_id: &str) -> String {
    crate::apps::name(app_id)
}

fn menu_model(tr: &Translations, active: &Visible, name: &str) -> gio::Menu {
    let [about, preferences, quit_action, new_window, help_action] = active.actions;
    let mut args = FluentArgs::new();
    args.set("app", name);
    let item = |label: String, action: &str| gio::MenuItem::new(Some(&label), Some(action));
    let section = |items: &[gio::MenuItem]| {
        let section = gio::Menu::new();
        items.iter().for_each(|item| section.append_item(item));
        section
    };
    let menubar = gio::Menu::new();

    let app = gio::Menu::new();
    if about {
        app.append_section(
            None,
            &section(&[item(tr.get_with("app-menu-about", &args), "focused.about")]),
        );
    }
    if preferences {
        app.append_section(
            None,
            &section(&[item(tr.get("app-menu-preferences"), "focused.preferences")]),
        );
    }
    // 종료 동작을 내보내지 않는 앱은 창을 모두 닫아 끝낸다
    let quit = if quit_action {
        "focused.quit"
    } else {
        "toplevel.quit-app"
    };
    app.append_section(
        None,
        &section(&[item(tr.get_with("app-menu-quit", &args), quit)]),
    );
    menubar.append_submenu(Some(name), &app);

    let file = gio::Menu::new();
    if new_window {
        file.append_item(&item(tr.get("app-menu-new-window"), "focused.new-window"));
    }
    file.append_item(&item(tr.get("app-menu-close"), "toplevel.close"));
    menubar.append_submenu(Some(&tr.get("app-menu-file")), &file);

    let window = gio::Menu::new();
    window.append_item(&item(tr.get("app-menu-zoom"), "toplevel.zoom"));
    if !active.fullscreen {
        window.append_item(&item(tr.get("app-menu-tile-left"), "toplevel.tile-left"));
        window.append_item(&item(tr.get("app-menu-tile-right"), "toplevel.tile-right"));
    }
    let fullscreen = if active.fullscreen {
        "app-menu-fullscreen-leave"
    } else {
        "app-menu-fullscreen-enter"
    };
    window.append_item(&item(tr.get(fullscreen), "toplevel.fullscreen"));
    menubar.append_submenu(Some(&tr.get("app-menu-window")), &window);

    if help_action {
        let help = gio::Menu::new();
        help.append_item(&item(
            tr.get_with("app-menu-help-app", &args),
            "focused.help",
        ));
        menubar.append_submenu(Some(&tr.get("app-menu-help")), &help);
    }
    menubar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_path_follows_gapplication_rules() {
        assert_eq!(object_path("org.gnome.TextEditor"), "/org/gnome/TextEditor");
        assert_eq!(object_path("org.example.my-app"), "/org/example/my_app");
    }

    #[test]
    fn apps_without_an_application_id_have_no_remote_actions() {
        // foot처럼 GApplication이 아닌 앱의 app_id는 D-Bus 이름이 될 수 없다
        assert!(remote_actions("foot").is_none());
    }
}

// Run in the same GTK test process as the accessibility checks. GTK must
// only be initialized on one thread, also when cargo runs tests in parallel.
#[cfg(test)]
pub(super) fn check_menu_changes() {
    use std::time::Instant;
    let tr = Translations::from_source("en", crate::TRANSLATIONS[1].1);
    let root = gio::Menu::new();
    let bar = gtk::PopoverMenuBar::from_model(Some(&root));
    let mut watched = Vec::new();
    let mut previous: Option<Visible> = None;
    let rows: Vec<_> = (0..64)
        .map(|i| Visible {
            app_id: format!("Test {i}"),
            fullscreen: i & 32 != 0,
            actions: std::array::from_fn(|bit| i & (1 << bit) != 0),
        })
        .collect();
    fn labels(m: &gio::MenuModel) -> Vec<String> {
        let mut result = Vec::new();
        for i in 0..m.n_items() {
            for key in [gio::MENU_ATTRIBUTE_LABEL, gio::MENU_ATTRIBUTE_ACTION] {
                if let Some(value) = m.item_attribute_value(i, key, None) {
                    result.push(value.to_string());
                }
            }
            for key in [gio::MENU_LINK_SUBMENU, gio::MENU_LINK_SECTION] {
                if let Some(sub) = m.item_link(i, key) {
                    result.extend(labels(&sub));
                }
            }
        }
        result
    }
    for next in rows.iter().chain(rows.iter().rev()) {
        let expected = menu_model(&tr, next, &next.app_id);
        let window = bar
            .first_child()
            .and_then(|w| w.next_sibling())
            .and_then(|w| w.next_sibling());
        reconcile(&root, previous.as_ref(), next, &expected);
        crate::menu_names::follow_bar(&bar, &mut watched);
        assert_eq!(labels(root.upcast_ref()), labels(expected.upcast_ref()));
        assert_eq!(root.n_items(), if next.actions[4] { 4 } else { 3 });
        if previous
            .as_ref()
            .is_some_and(|old| old.fullscreen == next.fullscreen)
        {
            let current = bar
                .first_child()
                .unwrap()
                .next_sibling()
                .unwrap()
                .next_sibling()
                .unwrap();
            assert_eq!(
                window,
                Some(current),
                "unchanged Window widget was recreated"
            );
        }
        previous = Some(next.clone());
    }
    root.remove_all();
    assert!(bar.first_child().is_none());
    let old_bar = gtk::PopoverMenuBar::from_model(None::<&gio::MenuModel>);
    let mut old_watches = Vec::new();
    let focus: Vec<_> = (0..64)
        .map(|i| Visible {
            app_id: format!("Window {i}"),
            actions: [false; 5],
            fullscreen: false,
        })
        .collect();
    let start = Instant::now();
    for next in &focus {
        let m = menu_model(&tr, next, &next.app_id);
        old_bar.set_menu_model(Some(&m));
        crate::menu_names::follow_bar(&old_bar, &mut old_watches);
    }
    let full = start.elapsed();
    let start = Instant::now();
    for (i, next) in focus.iter().enumerate() {
        let m = menu_model(&tr, next, &next.app_id);
        reconcile(&root, i.checked_sub(1).map(|j| &focus[j]), next, &m);
        crate::menu_names::follow_bar(&bar, &mut watched);
    }
    eprintln!(
        "64 focus updates: full={full:?} incremental={:?}",
        start.elapsed()
    );
}

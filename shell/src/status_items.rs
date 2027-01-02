// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 앱이 넣는 메뉴 막대 항목 (macOS의 menu bar extra, 리눅스의 StatusNotifierItem).
//! 셸이 StatusNotifierWatcher와 호스트를 맡아, 앱(메신저, 동기화 도구 등)이 등록한 항목을
//! 시스템 항목 왼쪽에 아이콘으로 보인다. 누르면 앱이 com.canonical.dbusmenu로 내보낸 메뉴가
//! 열리고, 메뉴가 없는 항목은 앱에 Activate를 보낸다. 사용자는 시스템 설정의 메뉴 막대
//! 페이지에서 앱 항목을 모두 숨길 수 있다(show-status-items).

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::Path,
    rc::Rc,
};

use gtk4::{self as gtk, gdk, gio, glib, prelude::*};

use crate::extras::Visibility;

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
const DEFAULT_ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_INTERFACE: &str = "com.canonical.dbusmenu";
#[cfg(test)]
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// 셸이 따로 그리는 항목 (fcitx5 입력기는 입력 소스 항목이 맡는다)
const HIDDEN_IDS: &[&str] = &["Fcitx"];
const ICON_SIZE: i32 = 16;

const WATCHER_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierWatcher">
    <method name="RegisterStatusNotifierItem">
      <arg name="service" type="s" direction="in"/>
    </method>
    <method name="RegisterStatusNotifierHost">
      <arg name="service" type="s" direction="in"/>
    </method>
    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
    <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
    <property name="ProtocolVersion" type="i" access="read"/>
    <signal name="StatusNotifierItemRegistered"><arg type="s"/></signal>
    <signal name="StatusNotifierItemUnregistered"><arg type="s"/></signal>
    <signal name="StatusNotifierHostRegistered"/>
    <signal name="StatusNotifierHostUnregistered"/>
  </interface>
</node>
"#;

/// 등록된 항목 하나: 앱의 버스 이름과 객체 경로
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Address {
    bus: String,
    path: String,
}

impl Address {
    /// RegisterStatusNotifierItem의 인자는 버스 이름이거나(경로는 기본값) 객체 경로다(버스는 보낸 쪽)
    fn parse(service: &str, sender: &str) -> Self {
        if service.starts_with('/') {
            Self {
                bus: sender.to_owned(),
                path: service.to_owned(),
            }
        } else {
            Self {
                bus: service.to_owned(),
                path: DEFAULT_ITEM_PATH.to_owned(),
            }
        }
    }

    fn id(&self) -> String {
        format!("{}{}", self.bus, self.path)
    }
}

struct Inner {
    container: gtk::Box,
    items: RefCell<HashMap<Address, RegisteredItem>>,
    pending: RefCell<HashSet<(Address, String)>>,
}

struct RegisteredItem {
    view: Rc<ItemView>,
    watch: crate::dbus::NameWatch,
}

impl Drop for RegisteredItem {
    fn drop(&mut self) {
        self.watch.stop();
    }
}

/// 메뉴 막대에 넣는 항목 상자를 만들고 Watcher를 연다
pub fn build() -> gtk::Box {
    let container = gtk::Box::builder().spacing(2).build();
    let visibility = Visibility::new(&container, "show-status-items");
    visibility.set_available(true);
    let inner = Rc::new(Inner {
        container: container.clone(),
        items: RefCell::default(),
        pending: RefCell::default(),
    });
    let (acquired, keep) = (inner.clone(), visibility);
    gio::bus_own_name(
        gio::BusType::Session,
        WATCHER_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |connection, _| {
            let _ = &keep;
            register_watcher(&acquired, &connection);
        },
        |connection, _| emit(&connection, "StatusNotifierHostRegistered", None),
        |_, name| eprintln!("bunt-shell: could not own {name}; app menu bar items are off"),
    );
    container
}

fn register_watcher(inner: &Rc<Inner>, connection: &gio::DBusConnection) {
    let info = gio::DBusNodeInfo::for_xml(WATCHER_XML)
        .ok()
        .and_then(|node| node.lookup_interface(WATCHER_NAME));
    let Some(info) = info else {
        return;
    };
    let (calls, props) = (Rc::downgrade(inner), Rc::downgrade(inner));
    let registered = connection
        .register_object(WATCHER_PATH, &info)
        .method_call(
            move |connection, sender, _, _, method, params, invocation| {
                let Some(inner) = calls.upgrade() else {
                    return;
                };
                match method {
                    "RegisterStatusNotifierItem" => {
                        let service: String = params.child_value(0).get().unwrap_or_default();
                        let Some(sender) = sender else {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.InvalidArgs",
                                "Registration requires a sender",
                            );
                            return;
                        };
                        let address = Address::parse(&service, sender);
                        if !gio::dbus_is_name(&address.bus)
                            || glib::variant::ObjectPath::try_from(address.path.as_str()).is_err()
                        {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.InvalidArgs",
                                "Invalid status item address",
                            );
                            return;
                        }
                        invocation.return_value(None);
                        add_item(&inner, &connection, address, sender);
                    }
                    "RegisterStatusNotifierHost" => invocation.return_value(None),
                    _ => invocation.return_dbus_error(
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "unknown method",
                    ),
                }
            },
        )
        .property(move |_, _, _, _, name| match name {
            "RegisteredStatusNotifierItems" => {
                let ids: Vec<String> = props
                    .upgrade()
                    .map(|inner| inner.items.borrow().keys().map(Address::id).collect())
                    .unwrap_or_default();
                ids.to_variant()
            }
            "ProtocolVersion" => 0i32.to_variant(),
            // IsStatusNotifierHostRegistered: 셸이 호스트다
            _ => true.to_variant(),
        })
        .build();
    if let Err(err) = registered {
        eprintln!("bunt-shell: StatusNotifierWatcher: {err}");
    }
}

fn emit(connection: &gio::DBusConnection, signal: &str, args: Option<&glib::Variant>) {
    // 버스가 끊겨 항목을 모두 치울 때는 알릴 곳이 없다
    if connection.is_closed() {
        return;
    }
    if let Err(err) = connection.emit_signal(None, WATCHER_PATH, WATCHER_NAME, signal, args) {
        eprintln!("bunt-shell: {signal}: {err}");
    }
}

fn add_item(inner: &Rc<Inner>, connection: &gio::DBusConnection, address: Address, sender: &str) {
    let key = (address.clone(), sender.to_owned());
    if inner
        .items
        .borrow()
        .get(&address)
        .is_some_and(|item| item.view.proxy.name().as_deref() == Some(sender))
        || !inner.pending.borrow_mut().insert(key.clone())
    {
        return;
    }
    let weak = Rc::downgrade(inner);
    let connection = connection.clone();
    glib::spawn_future_local(async move {
        let result = gio::DBusProxy::new_future(
            &connection,
            gio::DBusProxyFlags::DO_NOT_AUTO_START,
            None,
            Some(&key.1),
            &address.path,
            ITEM_INTERFACE,
        )
        .await;
        // A well-known name can move to another process. Bind property reads,
        // activation and menus to the unique name that registered this item.
        let owns_name = if address.bus == key.1 {
            true
        } else {
            connection
                .call_future(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "GetNameOwner",
                    Some(&(&address.bus,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    2000,
                )
                .await
                .ok()
                .and_then(|reply| reply.get::<(String,)>())
                .is_some_and(|(owner,)| owner == key.1)
        };
        let Some(inner) = weak.upgrade() else {
            return;
        };
        inner.pending.borrow_mut().remove(&key);
        let Ok(proxy) = result else {
            return;
        };
        if !owns_name || proxy.name_owner().is_none() {
            return;
        }
        // The same publisher can register one object by path or by its bus name.
        if inner.items.borrow().iter().any(|(registered, item)| {
            registered.path == address.path && item.view.proxy.name().as_deref() == Some(&key.1)
        }) {
            return;
        }
        let old = inner.items.borrow_mut().remove(&address);
        if let Some(old) = old {
            unregister(&inner, &connection, &address, old);
        }
        let view = item_widget(proxy);
        let gone = Rc::downgrade(&inner);
        let taken = gone.clone();
        let (taken_address, gone_address) = (address.clone(), address.clone());
        let (taken_owner, gone_owner) = (key.1.clone(), key.1);
        let bus = connection.clone();
        let watch = crate::dbus::watch_name_owner(
            &connection,
            &address.bus,
            gio::BusNameWatcherFlags::NONE,
            move |connection, owner| {
                if owner != taken_owner
                    && let Some(inner) = taken.upgrade()
                {
                    remove_item(&inner, &connection, &taken_address, &taken_owner);
                }
            },
            move || {
                if let Some(inner) = gone.upgrade() {
                    remove_item(&inner, &bus, &gone_address, &gone_owner);
                }
            },
        );
        inner.container.append(&view.widget);
        inner
            .items
            .borrow_mut()
            .insert(address.clone(), RegisteredItem { view, watch });
        emit(
            &connection,
            "StatusNotifierItemRegistered",
            Some(&(address.id(),).to_variant()),
        );
    });
}

fn remove_item(inner: &Inner, connection: &gio::DBusConnection, address: &Address, owner: &str) {
    let mut items = inner.items.borrow_mut();
    if !items
        .get(address)
        .is_some_and(|item| item.view.proxy.name().as_deref() == Some(owner))
    {
        return;
    }
    let old = items.remove(address).unwrap();
    drop(items);
    unregister(inner, connection, address, old);
}

fn unregister(
    inner: &Inner,
    connection: &gio::DBusConnection,
    address: &Address,
    item: RegisteredItem,
) {
    item.view.remove_button();
    inner.container.remove(&item.view.widget);
    emit(
        connection,
        "StatusNotifierItemUnregistered",
        Some(&(address.id(),).to_variant()),
    );
}

type ItemProperties = HashMap<String, glib::Variant>;
const ITEM_PROPERTIES: &[(&str, &str)] = &[
    ("Id", "s"),
    ("Title", "s"),
    ("Status", "s"),
    ("Menu", "o"),
    ("IconThemePath", "s"),
    ("IconName", "s"),
    ("IconPixmap", "a(iiay)"),
    ("AttentionIconName", "s"),
    ("AttentionIconPixmap", "a(iiay)"),
];

fn property_text<'a>(properties: &'a ItemProperties, name: &str) -> &'a str {
    properties
        .get(name)
        .and_then(glib::Variant::str)
        .unwrap_or_default()
}

struct ItemView {
    widget: gtk::Box,
    image: gtk::Image,
    proxy: gio::DBusProxy,
    theme: RefCell<Option<(String, gtk::IconTheme)>>,
    menu_path: RefCell<Option<glib::variant::ObjectPath>>,
    announced: RefCell<ItemProperties>,
    refreshing: Cell<bool>,
    refresh_again: Cell<bool>,
}

impl ItemView {
    fn update(&self, properties: &ItemProperties) {
        self.update_button(properties);
        let button = self.widget.first_child().unwrap();
        let id = property_text(properties, "Id");
        let title = property_text(properties, "Title");
        let label = if title.is_empty() { id } else { title };
        self.widget
            .set_tooltip_text((!label.is_empty()).then_some(label));
        if label.is_empty() {
            button.reset_property(gtk::AccessibleProperty::Label);
        } else {
            button.update_property(&[gtk::accessible::Property::Label(label)]);
        }
        let status = property_text(properties, "Status");
        self.widget
            .set_visible(status != "Passive" && !HIDDEN_IDS.contains(&id));
        self.update_icon(properties, status == "NeedsAttention");
    }

    fn remove_button(&self) {
        if let Some(old) = self.widget.first_child() {
            if let Some(menu) = old.downcast_ref::<gtk::MenuButton>() {
                if let Some(popover) = menu.popover() {
                    popover.popdown();
                    popover.insert_action_group("sni", gio::ActionGroup::NONE);
                }
                menu.set_popover(gtk::Popover::NONE);
                menu.set_child(gtk::Widget::NONE);
            } else if let Some(button) = old.downcast_ref::<gtk::Button>() {
                button.set_child(gtk::Widget::NONE);
            }
            self.widget.remove(&old);
        }
    }

    fn update_button(&self, properties: &ItemProperties) {
        let path = properties
            .get("Menu")
            .and_then(|value| value.get::<glib::variant::ObjectPath>())
            .filter(|path| !matches!(path.as_str(), "/" | "/NO_DBUSMENU"));
        if self.widget.first_child().is_some() && path == *self.menu_path.borrow() {
            return;
        }
        self.remove_button();
        let button: gtk::Widget = if let Some(path) = &path {
            let button = gtk::MenuButton::builder()
                .child(&self.image)
                .css_classes(["status-item"])
                .build();
            let menu = DbusMenu::new(
                &self.proxy.connection(),
                &self.proxy.name().unwrap(),
                path.as_str(),
            );
            let popover = gtk::PopoverMenu::from_model(Some(&menu.model));
            // Scope menu actions to the popover so button activation opens the menu.
            popover.insert_action_group("sni", Some(&menu.actions));
            popover.set_has_arrow(false);
            crate::menu_names::follow(&popover);
            button.set_popover(Some(&popover));
            crate::popups::guard(&button);
            popover.connect_show(move |_| menu.about_to_show());
            button.upcast()
        } else {
            let button = gtk::Button::builder()
                .child(&self.image)
                .css_classes(["status-item"])
                .build();
            let target = self.proxy.clone();
            button.connect_clicked(move |button| {
                if button.parent().is_some() {
                    crate::dbus::call(&target, "Activate", Some(&(0i32, 0i32).to_variant()));
                }
            });
            button.upcast()
        };
        self.widget.append(&button);
        self.menu_path.replace(path);
    }

    fn update_icon(&self, properties: &ItemProperties, needs_attention: bool) {
        let path = property_text(properties, "IconThemePath");
        let system_theme = gtk::IconTheme::for_display(&self.image.display());
        let mut private_theme = self.theme.borrow_mut();
        if !Path::new(path).is_absolute() {
            *private_theme = None;
        } else if private_theme.as_ref().is_none_or(|(old, _)| old != path) {
            let theme = gtk::IconTheme::new();
            // A search path belongs to its publishing item, not the desktop theme.
            theme.set_search_path(&[Path::new(path)]);
            theme.set_theme_name(Some("hicolor"));
            *private_theme = Some((path.to_owned(), theme));
        }
        let themes = private_theme
            .iter()
            .map(|(_, theme)| theme)
            .chain([&system_theme]);
        let scale = self.image.scale_factor();
        let resolve = |name_property, pixmap_property| {
            let name = property_text(properties, name_property);
            let named_icon = if Path::new(name).is_absolute() {
                Path::new(name).is_file().then(|| {
                    gtk::IconPaintable::for_file(&gio::File::for_path(name), ICON_SIZE, scale)
                        .upcast::<gdk::Paintable>()
                })
            } else {
                themes.clone().find_map(|theme| {
                    let symbolic = format!("{name}-symbolic");
                    let name = if !name.ends_with("-symbolic") && theme.has_icon(&symbolic) {
                        &symbolic
                    } else if theme.has_icon(name) {
                        name
                    } else {
                        return None;
                    };
                    Some(
                        theme
                            .lookup_icon(
                                name,
                                &[],
                                ICON_SIZE,
                                scale,
                                self.image.direction(),
                                gtk::IconLookupFlags::empty(),
                            )
                            .upcast::<gdk::Paintable>(),
                    )
                })
            };
            named_icon.or_else(|| {
                pixmap(
                    properties.get(pixmap_property)?,
                    ICON_SIZE.saturating_mul(scale),
                )
                .map(|texture| texture.upcast())
            })
        };
        let paintable = needs_attention
            .then(|| resolve("AttentionIconName", "AttentionIconPixmap"))
            .flatten()
            .or_else(|| resolve("IconName", "IconPixmap"));
        if let Some(paintable) = paintable {
            self.image.set_paintable(Some(&paintable));
        } else {
            self.image
                .set_icon_name(Some("application-x-executable-symbolic"));
        }
    }

    fn refresh(self: &Rc<Self>) {
        if self.refreshing.replace(true) {
            self.refresh_again.set(true);
            return;
        }
        let weak = Rc::downgrade(self);
        let proxy = self.proxy.clone();
        glib::spawn_future_local(async move {
            loop {
                let mut properties = read_properties(&proxy).await;
                let Some(view) = weak.upgrade().filter(|view| view.widget.parent().is_some())
                else {
                    break;
                };
                // A newer signal invalidates the entire in-flight snapshot.
                if view.refresh_again.replace(false) {
                    continue;
                }
                let mut announced = view.announced.borrow_mut();
                announced.retain(|name, _| !properties.contains_key(name));
                properties.extend(
                    announced
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone())),
                );
                view.update(&properties);
                view.refreshing.set(false);
                break;
            }
        });
    }
}

async fn read_properties(proxy: &gio::DBusProxy) -> ItemProperties {
    let mut properties = proxy
        .call_future(
            "org.freedesktop.DBus.Properties.GetAll",
            Some(&(ITEM_INTERFACE,).to_variant()),
            gio::DBusCallFlags::NONE,
            2000,
        )
        .await
        .ok()
        .and_then(|reply| reply.get::<(ItemProperties,)>())
        .map(|(properties,)| properties)
        .unwrap_or_default();
    // Older publishers can implement Get while omitting GetAll or particular fields.
    for &(name, signature) in ITEM_PROPERTIES {
        if properties
            .get(name)
            .is_some_and(|value| value.type_().as_str() == signature)
        {
            continue;
        }
        properties.remove(name);
        if let Some((value,)) = proxy
            .call_future(
                "org.freedesktop.DBus.Properties.Get",
                Some(&(ITEM_INTERFACE, name).to_variant()),
                gio::DBusCallFlags::NONE,
                2000,
            )
            .await
            .ok()
            .and_then(|reply| reply.get::<(glib::Variant,)>())
            .filter(|(value,)| value.type_().as_str() == signature)
        {
            properties.insert(name.to_owned(), value);
        }
    }
    properties
}

/// IconPixmap uses ARGB32 in network byte order.
fn pixmap(value: &glib::Variant, desired_width: i32) -> Option<gdk::Texture> {
    let pixmaps: Vec<(i32, i32, Vec<u8>)> = value.get()?;
    let (width, height, mut argb, stride) = pixmaps
        .into_iter()
        .filter_map(|(width, height, data)| {
            let stride = usize::try_from(width).ok()?.checked_mul(4)?;
            let len = stride.checked_mul(usize::try_from(height).ok()?)?;
            (len != 0 && len == data.len()).then_some((width, height, data, stride))
        })
        .min_by_key(|(width, _, _, _)| width.abs_diff(desired_width))?;
    for pixel in argb.chunks_exact_mut(4) {
        pixel.rotate_left(1);
    }
    Some(
        gdk::MemoryTexture::new(
            width,
            height,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(argb),
            stride,
        )
        .upcast(),
    )
}

fn item_widget(proxy: gio::DBusProxy) -> Rc<ItemView> {
    let image = gtk::Image::new();
    image.set_pixel_size(ICON_SIZE);
    let widget = gtk::Box::default();
    widget.set_visible(false);
    let view = Rc::new(ItemView {
        widget,
        image,
        proxy,
        theme: RefCell::default(),
        menu_path: RefCell::default(),
        announced: RefCell::default(),
        refreshing: Cell::new(false),
        refresh_again: Cell::new(false),
    });
    let weak = Rc::downgrade(&view);
    view.proxy
        .connect_local("g-properties-changed", false, move |values| {
            let view = weak.upgrade()?;
            let changed = values
                .get(1)?
                .get::<glib::Variant>()
                .ok()?
                .get::<ItemProperties>()?;
            let invalidated = values.get(2)?.get::<Vec<String>>().ok()?;
            {
                let mut announced = view.announced.borrow_mut();
                for name in invalidated {
                    announced.remove(&name);
                }
                announced.extend(changed.into_iter().filter(|(name, value)| {
                    ITEM_PROPERTIES
                        .iter()
                        .any(|(key, signature)| name == key && value.type_().as_str() == *signature)
                }));
            }
            view.refresh();
            None
        });
    let weak = Rc::downgrade(&view);
    view.proxy.connect_local("g-signal", false, move |values| {
        let signal: String = values.get(2)?.get().ok()?;
        if signal.starts_with("New")
            && let Some(view) = weak.upgrade()
        {
            {
                let mut announced = view.announced.borrow_mut();
                let changed: &[&str] = match signal.as_str() {
                    "NewMenu" => &["Menu"],
                    "NewIcon" => &["IconName", "IconPixmap"],
                    "NewAttentionIcon" => &["AttentionIconName", "AttentionIconPixmap"],
                    "NewIconThemePath" => &["IconThemePath"],
                    "NewStatus" => &["Status"],
                    "NewTitle" => &["Title"],
                    _ => &[],
                };
                for name in changed {
                    announced.remove(*name);
                }
                if signal == "NewStatus"
                    && let Some((status,)) = values
                        .get(3)
                        .and_then(|value| value.get::<glib::Variant>().ok())
                        .and_then(|value| value.get::<(String,)>())
                {
                    announced.insert("Status".to_owned(), status.to_variant());
                }
            }
            view.refresh();
        }
        None
    });
    view.refresh();
    view
}

/// 앱이 com.canonical.dbusmenu로 내보낸 메뉴를 GMenu로 옮긴 것
#[derive(Clone)]
struct DbusMenu(Rc<MenuInner>);

struct MenuInner {
    connection: gio::DBusConnection,
    bus: String,
    path: String,
    model: gio::Menu,
    actions: gio::SimpleActionGroup,
    revision: Cell<u64>,
    /// 메뉴가 바뀌었다는 신호 구독. 메뉴와 함께 사라진다
    subscription: RefCell<Option<gio::SignalSubscription>>,
}

impl std::ops::Deref for DbusMenu {
    type Target = MenuInner;
    fn deref(&self) -> &MenuInner {
        &self.0
    }
}

/// dbusmenu 레이아웃의 한 항목: (id, 속성, 자식들)
type Layout = (i32, HashMap<String, glib::Variant>, Vec<glib::Variant>);

/// dbusmenu 항목의 동작 이름 (동작 묶음 "sni" 안)
fn action_name(id: i32) -> String {
    format!("item-{id}")
}

/// GetLayout의 자식 항목들을 model에 넣고, 누를 수 있는 항목마다 (dbusmenu id, 켜짐)을 `items`에
/// 더한다. 구분선이 나오면 새 묶음(section)을 열고, 하위 메뉴는 그 안으로 들어간다
fn fill_model(model: &gio::Menu, children: &[glib::Variant], items: &mut Vec<(i32, bool)>) {
    let mut seen_submenus = std::collections::HashMap::new();
    fill_model_inner(model, children, items, &mut seen_submenus);
}

fn fill_model_inner(
    model: &gio::Menu,
    children: &[glib::Variant],
    items: &mut Vec<(i32, bool)>,
    seen_submenus: &mut std::collections::HashMap<String, usize>,
) {
    let mut section = gio::Menu::new();
    for child in children {
        // 자식(av)은 glib-rs가 Vec<Variant>로 읽을 때 상자(v)를 이미 벗겼다(FromVariant for Variant). 한 번 더
        // 벗기면(as_variant) GLib이 항목마다 g_variant_get_variant 경고를 내고 None을 돌려줘, 메뉴가 대체
        // 길로만 채워졌다. 그대로 읽는다
        let Some((id, props, grandchildren)) = child.get::<Layout>() else {
            continue;
        };
        let text = |name: &str| props.get(name).and_then(|value| value.get::<String>());
        let flag = |name: &str, default: bool| {
            props
                .get(name)
                .and_then(|value| value.get::<bool>())
                .unwrap_or(default)
        };
        if !flag("visible", true) {
            continue;
        }
        if text("type").as_deref() == Some("separator") {
            if section.n_items() > 0 {
                model.append_section(None, &section);
                section = gio::Menu::new();
            }
            continue;
        }
        let mut label = plain_label(&text("label").unwrap_or_default());
        let toggled = props
            .get("toggle-state")
            .and_then(|value| value.get::<i32>())
            == Some(1);
        if toggled {
            label = format!("✓ {label}");
        }
        if text("children-display").as_deref() == Some("submenu") {
            let submenu = gio::Menu::new();
            fill_model_inner(&submenu, &grandchildren, items, seen_submenus);
            let base_label = if label.is_empty() {
                format!("submenu-{}", id.unsigned_abs())
            } else {
                label
            };
            let count = seen_submenus.entry(base_label.clone()).or_insert(0);
            let unique_label = if *count == 0 {
                base_label
            } else {
                format!("{base_label}{}", "\u{200B}".repeat(*count))
            };
            *count += 1;
            section.append_submenu(Some(&unique_label), &submenu);
            continue;
        }
        items.push((id, flag("enabled", true)));
        section.append(Some(&label), Some(&format!("sni.{}", action_name(id))));
    }
    if section.n_items() > 0 {
        model.append_section(None, &section);
    }
}

/// 메뉴 글자의 니모닉 밑줄을 뺀다 ("_Open" → "Open", "__" → "_")
fn plain_label(label: &str) -> String {
    let mut out = String::new();
    let mut chars = label.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            if chars.peek() == Some(&'_') {
                out.push('_');
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

impl DbusMenu {
    fn new(connection: &gio::DBusConnection, bus: &str, path: &str) -> Self {
        let menu = Self(Rc::new(MenuInner {
            connection: connection.clone(),
            bus: bus.to_owned(),
            path: path.to_owned(),
            model: gio::Menu::new(),
            actions: gio::SimpleActionGroup::new(),
            revision: Cell::new(0),
            subscription: RefCell::default(),
        }));
        menu.reload();
        // 앱이 메뉴를 바꾸면 다시 읽는다
        let weak = Rc::downgrade(&menu.0);
        let subscription = connection.subscribe_to_signal(
            Some(bus),
            Some(MENU_INTERFACE),
            None,
            Some(path),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let changed = matches!(
                    signal.signal_name,
                    "LayoutUpdated" | "ItemsPropertiesUpdated"
                );
                if changed && let Some(inner) = weak.upgrade() {
                    DbusMenu(inner).reload();
                }
            },
        );
        menu.subscription.replace(Some(subscription));
        menu
    }

    fn about_to_show(&self) {
        let menu = self.clone();
        glib::spawn_future_local(async move {
            let reply = menu
                .connection
                .call_future(
                    Some(&menu.bus),
                    &menu.path,
                    MENU_INTERFACE,
                    "AboutToShow",
                    Some(&(0i32,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    -1,
                )
                .await;
            let changed = reply
                .ok()
                .and_then(|reply| reply.child_value(0).get::<bool>())
                .unwrap_or(false);
            if changed {
                menu.reload();
            }
        });
    }

    fn reload(&self) {
        let revision = self.revision.get().wrapping_add(1);
        self.revision.set(revision);
        let weak = Rc::downgrade(&self.0);
        let (connection, bus, path) =
            (self.connection.clone(), self.bus.clone(), self.path.clone());
        glib::spawn_future_local(async move {
            let properties: Vec<String> = Vec::new();
            let Ok(reply) = connection
                .call_future(
                    Some(&bus),
                    &path,
                    MENU_INTERFACE,
                    "GetLayout",
                    Some(&(0i32, -1i32, properties).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    2000,
                )
                .await
            else {
                return;
            };
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let menu = DbusMenu(inner);
            if menu.revision.get() != revision {
                return;
            }
            let Some((_, root)) = reply.get::<(u32, Layout)>() else {
                return;
            };
            menu.model.remove_all();
            for action in menu.actions.list_actions() {
                menu.actions.remove_action(&action);
            }
            menu.fill(&root.2);
        });
    }

    /// 자식 항목들을 메뉴 모델에 넣고, 누를 수 있는 항목마다 동작을 단다
    fn fill(&self, children: &[glib::Variant]) {
        let mut items = Vec::new();
        fill_model(&self.model, children, &mut items);
        for (id, enabled) in items {
            let action = gio::SimpleAction::new(&action_name(id), None);
            action.set_enabled(enabled);
            let weak = Rc::downgrade(&self.0);
            action.connect_activate(move |_, _| {
                if let Some(inner) = weak.upgrade() {
                    DbusMenu(inner).clicked(id);
                }
            });
            self.actions.add_action(&action);
        }
    }

    fn clicked(&self, id: i32) {
        let timestamp = (glib::monotonic_time() / 1000) as u32;
        let data = 0i32.to_variant();
        self.connection.call(
            Some(&self.bus),
            &self.path,
            MENU_INTERFACE,
            "Event",
            Some(&(id, "clicked", data, timestamp).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            -1,
            gio::Cancellable::NONE,
            |result| {
                if let Err(err) = result {
                    eprintln!("bunt-shell: menu bar item: {err}");
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_items_follow_their_publisher_and_icon_updates() {
        use std::{
            fs,
            process::Command,
            time::{Duration, Instant},
        };

        const CHILD: &str = "BUNT_STATUS_ITEMS_GTK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "status_items::tests::independent_items_follow_their_publisher_and_icon_updates", "--nocapture"])
                .env(CHILD, "1")
                .env("GTK_A11Y", "none")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        if gtk::init().is_err() {
            eprintln!("no display; skipping the status items GTK test");
            return;
        }
        let Some((_serial, bus)) = crate::service_dialog::test_bus() else {
            eprintln!("no dbus-daemon; skipping the status items GTK test");
            return;
        };
        let context = glib::MainContext::default();
        let connect = || {
            gio::DBusConnection::for_address_sync(
                &bus.bus_address().unwrap(),
                gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                    | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                None,
                gio::Cancellable::NONE,
            )
            .unwrap()
        };
        let wait_for = |ready: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready() {
                assert!(
                    Instant::now() < deadline,
                    "status item did not reach the expected state"
                );
                if !context.iteration(false) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };
        let node = gio::DBusNodeInfo::for_xml(&format!(
            r#"
            <node><interface name="{ITEM_INTERFACE}">
              <method name="Activate"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
              <property name="Id" type="s" access="read"/>
              <property name="Title" type="s" access="read"/>
              <property name="IconThemePath" type="s" access="read"/>
              <property name="IconName" type="s" access="read"/>
              <property name="Status" type="s" access="read"/>
              <property name="AttentionIconPixmap" type="a(iiay)" access="read"/>
            </interface><interface name="{PROPERTIES_INTERFACE}">
              <method name="GetAll"><arg type="s" direction="in"/><arg type="a{{sv}}" direction="out"/></method>
              <method name="Get"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="v" direction="out"/></method>
            </interface></node>
        "#
        ))
        .unwrap();
        let interface = node.lookup_interface(ITEM_INTERFACE).unwrap();
        let shell = connect();
        let inner = Rc::new(Inner {
            container: gtk::Box::new(gtk::Orientation::Horizontal, 0),
            items: RefCell::default(),
            pending: RefCell::default(),
        });
        let theme = gtk::IconTheme::for_display(&inner.container.display());
        let system_paths = theme.search_path();
        let dir = std::env::temp_dir().join(format!("bunt-status-icons-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        const SHARED_BUS_NAME: &str = "org.kde.StatusNotifierItem.Test";
        let activations = Rc::new(Cell::new(0));
        let request_name = |service: &gio::DBusConnection| {
            let reply = service
                .call_sync(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "RequestName",
                    Some(&(SHARED_BUS_NAME, 0u32).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    2000,
                    gio::Cancellable::NONE,
                )
                .unwrap();
            assert_eq!(reply.get::<(u32,)>(), Some((1,)));
        };
        let publishers = ["first", "second", "replacement"].map(|id| {
            let icon_path = dir.join(id);
            fs::create_dir(&icon_path).unwrap();
            let icon = icon_path.join("bunt-test-shared.svg");
            fs::write(
                &icon,
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"/>"#,
            )
            .unwrap();
            let properties = Rc::new(RefCell::new(ItemProperties::from([
                ("Id".into(), id.to_variant()),
                ("Title".into(), id.to_variant()),
                (
                    "IconThemePath".into(),
                    icon_path.to_str().unwrap().to_variant(),
                ),
                ("IconName".into(), "bunt-test-shared".to_variant()),
                ("Status".into(), "Active".to_variant()),
                (
                    "AttentionIconPixmap".into(),
                    vec![(1i32, 1i32, vec![255u8, 0, 255, 0])].to_variant(),
                ),
            ])));
            let service = connect();
            let current = properties.clone();
            let activated = activations.clone();
            let registration = service
                .register_object(DEFAULT_ITEM_PATH, &interface)
                .property(move |_, _, _, _, name| current.borrow()[name].clone())
                .method_call(move |_, _, _, _, _, _, invocation| {
                    activated.set(activated.get() + 1);
                    invocation.return_value(None);
                })
                .build()
                .unwrap();
            let unique_name = service.unique_name().unwrap();
            let address = if id == "second" {
                Address::parse(DEFAULT_ITEM_PATH, &unique_name)
            } else {
                Address::parse(SHARED_BUS_NAME, &unique_name)
            };
            if id != "replacement" {
                if id == "first" {
                    request_name(&service);
                }
                // Both requests arrive before the first proxy is ready.
                add_item(&inner, &shell, address.clone(), &unique_name);
                add_item(&inner, &shell, address.clone(), &unique_name);
            }
            (service, registration, properties, address, icon)
        });
        wait_for(&|| {
            inner.items.borrow().len() == 2
                && inner
                    .items
                    .borrow()
                    .values()
                    .all(|item| item.view.widget.is_visible())
                && inner.pending.borrow().is_empty()
        });
        assert_eq!(inner.container.observe_children().n_items(), 2);
        for (_, _, _, address, icon) in &publishers[..2] {
            let view = inner.items.borrow()[address].view.clone();
            let paintable = view
                .image
                .paintable()
                .unwrap()
                .downcast::<gtk::IconPaintable>()
                .unwrap();
            assert_eq!(paintable.file().unwrap().path().as_ref(), Some(icon));
        }
        assert_eq!(theme.search_path(), system_paths);

        let (service, _, properties, address, _) = &publishers[0];
        let view = inner.items.borrow()[address].view.clone();
        assert_eq!(view.proxy.name(), service.unique_name());
        let owner = service.unique_name().unwrap();
        let alternate = Address::parse(DEFAULT_ITEM_PATH, &owner);
        add_item(&inner, &shell, alternate, &owner);
        wait_for(&|| inner.pending.borrow().is_empty());
        assert_eq!(inner.container.observe_children().n_items(), 2);
        properties
            .borrow_mut()
            .insert("Status".into(), "NeedsAttention".to_variant());
        service
            .emit_signal(
                None,
                DEFAULT_ITEM_PATH,
                ITEM_INTERFACE,
                "NewAttentionIcon",
                None,
            )
            .unwrap();
        wait_for(&|| {
            view.image
                .paintable()
                .is_some_and(|icon| icon.is::<gdk::Texture>())
        });
        properties.borrow_mut().extend([
            ("Status".into(), "Passive".to_variant()),
            ("Title".into(), "".to_variant()),
            ("IconName".into(), "bunt-test-not-installed".to_variant()),
        ]);
        service
            .emit_signal(
                None,
                DEFAULT_ITEM_PATH,
                PROPERTIES_INTERFACE,
                "PropertiesChanged",
                Some(
                    &(
                        ITEM_INTERFACE,
                        properties.borrow().clone(),
                        Vec::<String>::new(),
                    )
                        .to_variant(),
                ),
            )
            .unwrap();
        wait_for(&|| !view.widget.is_visible());
        assert_eq!(
            view.image.icon_name().as_deref(),
            Some("application-x-executable-symbolic")
        );
        assert_eq!(view.widget.tooltip_text().as_deref(), Some("first"));

        let bulk_available = Rc::new(Cell::new(true));
        let held_reply: Rc<RefCell<Option<gio::DBusMethodInvocation>>> = Rc::default();
        let hold_next_bulk = Rc::new(Cell::new(false));
        let _legacy_properties = service
            .register_object(
                DEFAULT_ITEM_PATH,
                &node.lookup_interface(PROPERTIES_INTERFACE).unwrap(),
            )
            .method_call({
                let (bulk, hold, held, values) = (
                    bulk_available.clone(),
                    hold_next_bulk.clone(),
                    held_reply.clone(),
                    properties.clone(),
                );
                move |_, _, _, _, method, args, invocation| match method {
                    "GetAll" if hold.replace(false) => {
                        held.replace(Some(invocation));
                    }
                    "GetAll" if bulk.get() => {
                        let mut snapshot = values.borrow().clone();
                        // This publisher always omits Menu and Id from GetAll.
                        snapshot.remove("Menu");
                        snapshot.remove("Id");
                        invocation.return_value(Some(&(snapshot,).to_variant()));
                    }
                    "Get" => {
                        let (_, name) = args.get::<(String, String)>().unwrap();
                        if let Some(value) = values.borrow().get(&name) {
                            invocation.return_value(Some(&(value,).to_variant()));
                        } else {
                            invocation.return_dbus_error(
                                "org.freedesktop.DBus.Error.UnknownProperty",
                                &name,
                            );
                        }
                    }
                    _ => invocation
                        .return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", method),
                }
            })
            .build()
            .unwrap();
        let signal = |name| {
            service
                .emit_signal(None, DEFAULT_ITEM_PATH, ITEM_INTERFACE, name, None)
                .unwrap();
        };

        let menu_node = gio::DBusNodeInfo::for_xml(&format!(
            r#"<node><interface name="{MENU_INTERFACE}">
              <method name="GetLayout">
                <arg type="i" direction="in"/><arg type="i" direction="in"/><arg type="as" direction="in"/>
                <arg type="u" direction="out"/><arg type="(ia{{sv}}av)" direction="out"/>
              </method>
              <method name="Event"><arg type="i" direction="in"/><arg type="s" direction="in"/>
                <arg type="v" direction="in"/><arg type="u" direction="in"/></method>
            </interface></node>"#
        ))
        .unwrap();
        let menu_interface = menu_node.lookup_interface(MENU_INTERFACE).unwrap();
        let events: Rc<RefCell<Vec<String>>> = Rc::default();
        let _menus = ["/OldMenu", "/NewMenu"].map(|path| {
            let events = events.clone();
            service
                .register_object(path, &menu_interface)
                .method_call(move |_, _, _, _, method, _, invocation| {
                    if method == "GetLayout" {
                        let child = entry(5, &[("label", path.to_variant())], &[]);
                        let root = entry(0, &[], &[child]);
                        invocation.return_value(Some(&glib::Variant::tuple_from_iter([
                            1u32.to_variant(),
                            root,
                        ])));
                    } else {
                        events.borrow_mut().push(path.to_owned());
                        invocation.return_value(None);
                    }
                })
                .build()
                .unwrap()
        });
        let menu_button = || {
            view.widget
                .first_child()?
                .downcast::<gtk::MenuButton>()
                .ok()
        };
        let menu_label = |button: &gtk::MenuButton| {
            let popover = button.popover()?.downcast::<gtk::PopoverMenu>().ok()?;
            let model = popover.menu_model()?.downcast::<gio::Menu>().ok()?;
            sections(&model).first()?.first().map(|item| item.0.clone())
        };
        let (old_path, new_path) = (
            glib::variant::ObjectPath::try_from("/OldMenu").unwrap(),
            glib::variant::ObjectPath::try_from("/NewMenu").unwrap(),
        );
        let absolute_icon = publishers[0].4.with_file_name("absolute.svg");
        fs::write(
            &absolute_icon,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128"/>"#,
        )
        .unwrap();
        bulk_available.set(false);
        properties.borrow_mut().extend([
            ("Status".into(), "Active".to_variant()),
            ("Menu".into(), old_path.to_variant()),
            (
                "IconName".into(),
                absolute_icon.to_str().unwrap().to_variant(),
            ),
        ]);
        signal("NewMenu");
        wait_for(&|| menu_button().as_ref().and_then(menu_label).as_deref() == Some("/OldMenu"));
        assert!(view.widget.is_visible());
        let icon = view
            .image
            .paintable()
            .unwrap()
            .downcast::<gtk::IconPaintable>()
            .unwrap();
        assert_eq!(icon.file().unwrap().path().as_ref(), Some(&absolute_icon));
        assert_eq!(icon.intrinsic_width(), ICON_SIZE);
        let old_button = menu_button().unwrap();
        let old_popover = old_button.popover().unwrap();
        old_popover.activate_action("sni.item-5", None).unwrap();
        wait_for(&|| events.borrow().len() == 1);

        bulk_available.set(true);
        properties
            .borrow_mut()
            .insert("Menu".into(), new_path.to_variant());
        signal("NewMenu");
        wait_for(&|| menu_button().as_ref().and_then(menu_label).as_deref() == Some("/NewMenu"));
        assert!(old_button.popover().is_none());
        assert!(old_popover.activate_action("sni.item-5", None).is_err());
        menu_button()
            .unwrap()
            .popover()
            .unwrap()
            .activate_action("sni.item-5", None)
            .unwrap();
        wait_for(&|| events.borrow().len() == 2);
        assert_eq!(&*events.borrow(), &["/OldMenu", "/NewMenu"]);

        // This publisher can announce Menu without returning it from Get or GetAll.
        properties.borrow_mut().remove("Menu");
        let menu_change = ItemProperties::from([("Menu".into(), old_path.to_variant())]);
        let announce_menu = || {
            service
                .emit_signal(
                    None,
                    DEFAULT_ITEM_PATH,
                    PROPERTIES_INTERFACE,
                    "PropertiesChanged",
                    Some(&(ITEM_INTERFACE, &menu_change, Vec::<String>::new()).to_variant()),
                )
                .unwrap();
        };
        announce_menu();
        wait_for(&|| menu_button().as_ref().and_then(menu_label).as_deref() == Some("/OldMenu"));
        signal("NewMenu");
        wait_for(&|| menu_button().is_none());
        let activate = view
            .widget
            .first_child()
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        activate.emit_clicked();
        wait_for(&|| activations.get() == 1);

        // A slow earlier GetAll must never overwrite a later status or its click target.
        let mut stale = properties.borrow().clone();
        stale.insert("Title".into(), "stale".to_variant());
        let applied_stale = Rc::new(Cell::new(false));
        let observed = applied_stale.clone();
        view.widget
            .connect_notify_local(Some("tooltip-text"), move |widget, _| {
                if widget.tooltip_text().as_deref() == Some("stale") {
                    observed.set(true);
                }
            });
        hold_next_bulk.set(true);
        signal("NewTitle");
        wait_for(&|| held_reply.borrow().is_some());
        properties
            .borrow_mut()
            .insert("Id".into(), "Fcitx".to_variant());
        signal("NewIcon");
        wait_for(&|| view.refresh_again.get());
        held_reply
            .borrow_mut()
            .take()
            .unwrap()
            .return_value(Some(&(stale,).to_variant()));
        wait_for(&|| !view.widget.is_visible());
        assert!(!applied_stale.get());
        properties
            .borrow_mut()
            .insert("Id".into(), "first".to_variant());
        signal("NewIcon");
        wait_for(&|| view.widget.is_visible());

        announce_menu();
        wait_for(&|| menu_button().as_ref().and_then(menu_label).as_deref() == Some("/OldMenu"));
        let released_popover = menu_button().unwrap().popover().unwrap();
        let released = service
            .call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "ReleaseName",
                Some(&(SHARED_BUS_NAME,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                2000,
                gio::Cancellable::NONE,
            )
            .unwrap();
        assert_eq!(released.get::<(u32,)>(), Some((1,)));
        wait_for(&|| inner.items.borrow().len() == 1);
        assert!(!inner.items.borrow().contains_key(address));
        assert_eq!(inner.container.observe_children().n_items(), 1);
        assert!(!service.is_closed());
        assert!(
            released_popover
                .activate_action("sni.item-5", None)
                .is_err()
        );
        activate.emit_clicked();

        let (replacement, _, _, same_address, _) = &publishers[2];
        request_name(replacement);
        add_item(
            &inner,
            &shell,
            same_address.clone(),
            &replacement.unique_name().unwrap(),
        );
        wait_for(&|| {
            inner
                .items
                .borrow()
                .get(same_address)
                .is_some_and(|item| item.view.widget.is_visible())
        });
        let new = inner.items.borrow()[same_address].view.clone();
        assert_eq!(new.proxy.name(), replacement.unique_name());
        assert_eq!(new.widget.tooltip_text().as_deref(), Some("replacement"));
        assert!(new.widget.is_visible());
        assert_eq!(activations.get(), 1);
        assert_eq!(events.borrow().len(), 2);
        service.close_sync(gio::Cancellable::NONE).unwrap();
        replacement.close_sync(gio::Cancellable::NONE).unwrap();
        wait_for(&|| inner.items.borrow().len() == 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn items_register_by_bus_name_or_path() {
        assert_eq!(
            Address::parse("org.kde.StatusNotifierItem-42-1", ":1.7"),
            Address {
                bus: "org.kde.StatusNotifierItem-42-1".into(),
                path: "/StatusNotifierItem".into()
            }
        );
        assert_eq!(
            Address::parse("/org/ayatana/NotificationItem/app", ":1.9"),
            Address {
                bus: ":1.9".into(),
                path: "/org/ayatana/NotificationItem/app".into()
            }
        );
    }

    #[test]
    fn mnemonics_are_removed() {
        assert_eq!(plain_label("_Open"), "Open");
        assert_eq!(plain_label("Save__As"), "Save_As");
        assert_eq!(plain_label("Quit"), "Quit");
    }

    #[test]
    fn dbus_menu_ids_preserve_the_sign() {
        assert_ne!(action_name(-42), action_name(42));
        assert!(gio::Action::name_is_valid(&action_name(i32::MIN)));
    }

    /// dbusmenu 항목 하나 (ia{sv}av). 속성 값과 자식은 앱이 보내듯 상자(v)에 넣는다
    fn entry(
        id: i32,
        props: &[(&str, glib::Variant)],
        children: &[glib::Variant],
    ) -> glib::Variant {
        let props: HashMap<String, glib::Variant> = props
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        (id, props, children.to_vec()).to_variant()
    }

    /// 메뉴 모델의 묶음마다 항목 (레이블, 동작). 하위 메뉴는 동작 대신 "submenu: <항목 레이블들>"
    fn sections(menu: &gio::Menu) -> Vec<Vec<(String, String)>> {
        let label = |model: &gio::MenuModel, item| {
            model
                .item_attribute_value(item, gio::MENU_ATTRIBUTE_LABEL, None)
                .and_then(|value| value.get::<String>())
                .unwrap_or_default()
        };
        let action = |model: &gio::MenuModel, item| {
            if let Some(submenu) = model.item_link(item, gio::MENU_LINK_SUBMENU) {
                let labels: Vec<String> = (0..submenu.n_items())
                    .filter_map(|section| submenu.item_link(section, gio::MENU_LINK_SECTION))
                    .flat_map(|section| {
                        (0..section.n_items())
                            .map(|item| label(&section, item))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                return format!("submenu: {}", labels.join(", "));
            }
            model
                .item_attribute_value(item, gio::MENU_ATTRIBUTE_ACTION, None)
                .and_then(|value| value.get::<String>())
                .unwrap_or_default()
        };
        (0..menu.n_items())
            .filter_map(|index| menu.item_link(index, gio::MENU_LINK_SECTION))
            .map(|section| {
                (0..section.n_items())
                    .map(|item| (label(&section, item), action(&section, item)))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn app_menus_are_read_without_unboxing_twice() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        // 이미 벗긴 값을 다시 벗기면 GLib이 g_variant_get_variant 경고(critical)를 낸다
        let warnings = Arc::new(AtomicUsize::new(0));
        let counter = warnings.clone();
        let handler = glib::log_set_handler(
            Some("GLib"),
            glib::LogLevels::LEVEL_CRITICAL | glib::LogLevels::LEVEL_WARNING,
            false,
            false,
            move |_, _, message| {
                if message.contains("g_variant_get_variant") {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            },
        );
        let text = |value: &str| value.to_variant();
        let root = entry(
            0,
            &[("children-display", text("submenu"))],
            &[
                entry(1, &[("label", text("_Open"))], &[]),
                entry(
                    2,
                    &[("label", text("Hidden")), ("visible", false.to_variant())],
                    &[],
                ),
                entry(3, &[("type", text("separator"))], &[]),
                entry(
                    4,
                    &[
                        ("label", text("Sync")),
                        ("toggle-type", text("checkmark")),
                        ("toggle-state", 1i32.to_variant()),
                        ("enabled", false.to_variant()),
                    ],
                    &[],
                ),
                entry(
                    5,
                    &[
                        ("label", text("More")),
                        ("children-display", text("submenu")),
                    ],
                    &[entry(6, &[("label", text("About"))], &[])],
                ),
                entry(7, &[("type", text("separator"))], &[]),
            ],
        );
        // GetLayout의 답 (u(ia{sv}av))을 reload와 같은 길로 읽는다
        let reply = glib::Variant::tuple_from_iter([7u32.to_variant(), root]);
        let layout = reply.child_value(1).get::<Layout>().unwrap();
        let model = gio::Menu::new();
        let mut items = Vec::new();
        fill_model(&model, &layout.2, &mut items);
        glib::log_remove_handler(Some("GLib"), handler);

        assert_eq!(warnings.load(Ordering::SeqCst), 0);
        let owned = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(label, action)| ((*label).to_owned(), (*action).to_owned()))
                .collect()
        };
        // 숨긴 항목은 빠지고, 구분선이 묶음을 나누고, 끝의 구분선은 빈 묶음을 만들지 않는다
        assert_eq!(
            sections(&model),
            [
                owned(&[("Open", "sni.item-1")]),
                owned(&[("✓ Sync", "sni.item-4"), ("More", "submenu: About")]),
            ]
        );
        // 누를 수 있는 항목마다 동작이 하나다. 꺼진 항목은 꺼진 동작이다
        assert_eq!(items, [(1, true), (4, false), (6, true)]);
    }

    #[test]
    fn duplicate_submenu_labels_get_unique_stack_names() {
        let text = |value: &str| value.to_variant();
        let root = entry(
            0,
            &[("children-display", text("submenu"))],
            &[
                entry(
                    1,
                    &[
                        ("label", text("桌宠")),
                        ("children-display", text("submenu")),
                    ],
                    &[entry(2, &[("label", text("显示"))], &[])],
                ),
                entry(
                    3,
                    &[
                        ("label", text("桌宠")),
                        ("children-display", text("submenu")),
                    ],
                    &[entry(4, &[("label", text("隐藏"))], &[])],
                ),
            ],
        );
        let reply = glib::Variant::tuple_from_iter([1u32.to_variant(), root]);
        let layout = reply.child_value(1).get::<Layout>().unwrap();
        let model = gio::Menu::new();
        let mut items = Vec::new();
        fill_model(&model, &layout.2, &mut items);

        let sec = sections(&model);
        assert_eq!(sec.len(), 1);
        assert_eq!(sec[0].len(), 2);
        let (first_label, _) = &sec[0][0];
        let (second_label, _) = &sec[0][1];
        assert_ne!(first_label, second_label);
        assert_eq!(first_label.trim_end_matches('\u{200B}'), "桌宠");
        assert_eq!(second_label.trim_end_matches('\u{200B}'), "桌宠");
    }
}

// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::{cell::{Cell, RefCell}, rc::Rc};

use bunt_i18n::{FluentArgs, Translations};
use bunt_layout::{Axis, Divider, Layouts, Rect, UNIT, Zone};
use gtk4::{self as gtk, cairo, glib, prelude::*};

use crate::{dbus::{self, Remote}, widgets};

const SERVICE: &str = "org.buntos.Compositor";
const PATH: &str = "/org/buntos/Compositor";
const INTERFACE: &str = "org.buntos.Compositor1";

struct Draft {
    remote: Remote,
    saved: Layouts,
    layouts: Layouts,
    preset: usize,
    zone: Vec<bool>,
    divider: Option<Vec<bool>>,
    zones: Vec<Zone>,
    dividers: Vec<Divider>,
}

impl Draft {
    fn rebuild(&mut self) {
        (self.zones, self.dividers) = self.layouts.presets()[self.preset].partitions();
        if !self.zones.iter().any(|zone| zone.path == self.zone) {
            self.zone.clone_from(&self.zones[0].path);
        }
        if !self.dividers.iter().any(|divider| Some(&divider.path) == self.divider.as_ref()) {
            self.divider = self.dividers.first().map(|divider| divider.path.clone());
        }
    }
}

struct Drag {
    path: Vec<bool>,
    axis: Axis,
    ratio: i32,
    span: f64,
}

struct Editor {
    tr: Rc<Translations>,
    draft: RefCell<Option<Draft>>,
    busy: Cell<bool>,
    refreshing: Cell<bool>,
    confirming_close: Cell<bool>,
    drag: RefCell<Option<Drag>>,
    form: gtk::Box,
    names: gtk::StringList,
    preset: gtk::DropDown,
    name: gtk::Entry,
    defaults: [gtk::DropDown; 2],
    orientation: gtk::DropDown,
    preview: gtk::DrawingArea,
    zone: gtk::DropDown,
    divider: gtk::DropDown,
    ratio: gtk::SpinButton,
    split: [gtk::Button; 2],
    merge: gtk::Button,
    earlier: gtk::Button,
    later: gtk::Button,
    delete: gtk::Button,
    save: gtk::Button,
    retry: gtk::Button,
    status: gtk::Label,
}

pub(super) fn open(parent: &gtk::Window, tr: &Rc<Translations>) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .title(tr.get("window-layouts-title"))
        .default_width(620)
        .default_height(710)
        .build();
    let (scroller, form) = widgets::page();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    body.append(&scroller);
    window.set_child(Some(&body));

    let names = gtk::StringList::new(&[]);
    let name_pick = || gtk::DropDown::new(Some(names.clone()), None::<gtk::Expression>);
    let preset = name_pick();
    let name = gtk::Entry::builder().width_chars(12).max_width_chars(28).build();
    let earlier = button(tr, "window-layouts-earlier");
    let later = button(tr, "window-layouts-later");
    let duplicate = button(tr, "window-layouts-duplicate");
    let delete = button(tr, "window-layouts-delete");
    let presets = widgets::group(&form, Some(&tr.get("window-layouts-presets")), None);
    presets.append(&widgets::row(&tr.get("window-layouts-preset"), &preset));
    presets.append(&widgets::row(&tr.get("window-layouts-name"), &name));
    form.append(&actions(&[&duplicate, &earlier, &later, &delete]));

    let defaults = [name_pick(), name_pick()];
    let group = widgets::group(&form, Some(&tr.get("window-layouts-defaults")),
        Some(&tr.get("window-layouts-defaults-help")));
    for (choice, label) in defaults.iter().zip(["window-layouts-landscape", "window-layouts-portrait"]) {
        group.append(&widgets::row(&tr.get(label), choice));
    }

    let orientation = gtk::DropDown::from_strings(&[
        &tr.get("window-layouts-landscape"), &tr.get("window-layouts-portrait"),
    ]);
    let group = widgets::group(&form, Some(&tr.get("window-layouts-preview")), None);
    group.append(&widgets::row(&tr.get("window-layouts-preview-orientation"), &orientation));
    let preview = gtk::DrawingArea::builder().content_height(220).hexpand(true).build();
    form.append(&preview);
    let zone = gtk::DropDown::from_strings(&[]);
    let divider = gtk::DropDown::from_strings(&[]);
    let ratio = gtk::SpinButton::with_range(0.1, 99.9, 1.0);
    ratio.set_digits(1);
    ratio.set_numeric(true);
    let split = [button(tr, "window-layouts-split-columns"), button(tr, "window-layouts-split-rows")];
    let merge = button(tr, "window-layouts-merge");
    let group = widgets::group(&form, None, Some(&tr.get("window-layouts-preview-help")));
    group.append(&widgets::row(&tr.get("window-layouts-zone"), &zone));
    group.append(&widgets::row(&tr.get("window-layouts-divider"), &divider));
    group.append(&widgets::row(&tr.get("window-layouts-ratio"), &ratio));
    form.append(&actions(&[&split[0], &split[1], &merge]));

    let save = button(tr, "window-layouts-save");
    save.add_css_class("suggested-action");
    let close = button(tr, "window-layouts-close");
    let retry = button(tr, "window-layouts-retry");
    let header = gtk::HeaderBar::new();
    header.set_show_title_buttons(false);
    header.pack_start(&close);
    header.pack_end(&save);
    window.set_titlebar(Some(&header));
    let status = gtk::Label::builder().wrap(true).xalign(0.0).hexpand(true).build();
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.set_margin_start(16);
    footer.set_margin_end(16);
    footer.set_margin_bottom(12);
    footer.append(&status);
    footer.append(&retry);
    body.append(&footer);

    let editor = Rc::new(Editor {
        tr: tr.clone(), draft: RefCell::new(None), busy: Cell::new(false),
        refreshing: Cell::new(false), confirming_close: Cell::new(false), drag: RefCell::new(None),
        form, names, preset, name, defaults, orientation, preview, zone, divider, ratio, split, merge,
        earlier, later, delete, save, retry, status,
    });
    editor.connect(&duplicate);
    close.connect_clicked(glib::clone!(#[weak] window, move |_| window.close()));
    // The window owns the editor. Its widgets and async callbacks refer to it weakly where needed.
    let state = editor.clone();
    window.connect_close_request(move |window| state.close(window));
    editor.load();
    window.present();
}

fn button(tr: &Translations, id: &str) -> gtk::Button {
    gtk::Button::with_label(&tr.get(id))
}

fn actions(buttons: &[&gtk::Button]) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_halign(gtk::Align::Center);
    for &button in buttons {
        row.append(button);
    }
    row
}

impl Editor {
    fn connect(self: &Rc<Self>, duplicate: &gtk::Button) {
        let e = self;
        self.retry.connect_clicked(glib::clone!(#[weak] e, move |_| e.load()));
        self.save.connect_clicked(glib::clone!(#[weak] e, move |_| e.save()));
        self.preset.connect_selected_notify(glib::clone!(#[weak] e, move |choice| {
            if e.refreshing.get() { return; }
            {
                let mut draft = e.draft.borrow_mut();
                let draft = draft.as_mut().unwrap();
                draft.preset = choice.selected() as usize;
                e.reset_paths(draft);
                draft.rebuild();
            }
            e.refresh_preset();
        }));
        self.name.connect_changed(glib::clone!(#[weak] e, move |entry| {
            if e.refreshing.get() { return; }
            let renamed = {
                let mut draft = e.draft.borrow_mut();
                let draft = draft.as_mut().unwrap();
                draft.layouts.rename(draft.preset, &entry.text())
            };
            if renamed { e.refresh_names(); }
            if entry.text().trim().is_empty() {
                e.status.set_label(&e.tr.get("window-layouts-name-required"));
            } else {
                e.status.set_label("");
            }
            e.refresh_actions();
        }));
        for (portrait, default) in [false, true].into_iter().zip(&self.defaults) {
            default.connect_selected_notify(glib::clone!(#[weak] e, move |choice| {
                if e.refreshing.get() { return; }
                e.draft.borrow_mut().as_mut().unwrap().layouts.set_active(portrait, choice.selected() as usize);
                e.changed();
            }));
        }
        duplicate.connect_clicked(glib::clone!(#[weak] e, move |_| {
            e.edit_presets(|draft| {
                let mut args = FluentArgs::new();
                args.set("name", e.display_name(draft.layouts.presets()[draft.preset].name()));
                draft.preset = draft.layouts.duplicate(draft.preset, &e.tr.get_with("window-layouts-copy-name", &args));
            });
            e.name.grab_focus();
            e.name.select_region(0, -1);
        }));
        self.earlier.connect_clicked(glib::clone!(#[weak] e, move |_| e.move_preset(-1)));
        self.later.connect_clicked(glib::clone!(#[weak] e, move |_| e.move_preset(1)));
        self.delete.connect_clicked(glib::clone!(#[weak] e, move |_| {
            e.edit_presets(|draft| {
                draft.layouts.remove(draft.preset);
                draft.preset = draft.preset.min(draft.layouts.presets().len() - 1);
                e.reset_paths(draft);
            });
        }));
        self.orientation.connect_selected_notify(glib::clone!(#[weak] e, move |_| e.preview.queue_draw()));
        self.zone.connect_selected_notify(glib::clone!(#[weak] e, move |choice| {
            if !e.refreshing.get() { e.select_zone(choice.selected() as usize); }
        }));
        self.divider.connect_selected_notify(glib::clone!(#[weak] e, move |choice| {
            if !e.refreshing.get() { e.select_divider(choice.selected() as usize); }
        }));
        self.ratio.connect_value_changed(glib::clone!(#[weak] e, move |spin| {
            if e.refreshing.get() { return; }
            let path = e.draft.borrow().as_ref().unwrap().divider.clone();
            if let Some(path) = path {
                e.resize(&path, (spin.value() * f64::from(UNIT) / 100.0).round() as i32);
            }
        }));
        for (button, axis) in self.split.iter().zip([Axis::LeftRight, Axis::TopBottom]) {
            button.connect_clicked(glib::clone!(#[weak] e, move |_| {
                e.edit_geometry(true, |draft| {
                    let changed = draft.layouts.preset_mut(draft.preset).split(&draft.zone, axis);
                    if changed {
                        draft.divider = Some(draft.zone.clone());
                        draft.zone.push(false);
                    }
                    changed
                });
            }));
        }
        self.merge.connect_clicked(glib::clone!(#[weak] e, move |_| {
            e.edit_geometry(true, |draft| {
                let Some(path) = draft.divider.as_ref() else { return false };
                if !draft.layouts.preset_mut(draft.preset).merge(path) { return false; }
                draft.zone.clone_from(path);
                draft.divider = path.split_last().map(|(_, parent)| parent.to_vec());
                true
            });
        }));
        self.connect_preview();
    }

    fn close(self: &Rc<Self>, window: &gtk::Window) -> glib::Propagation {
        if (self.busy.get() && self.draft.borrow().is_some()) || self.confirming_close.get() {
            return glib::Propagation::Stop;
        }
        if !self.dirty() {
            return glib::Propagation::Proceed;
        }
        self.confirming_close.set(true);
        let dialog = gtk::AlertDialog::builder()
            .message(self.tr.get("window-layouts-discard-title"))
            .buttons([self.tr.get("window-layouts-keep-editing"), self.tr.get("window-layouts-discard")])
            .cancel_button(0)
            .default_button(0)
            .modal(true)
            .build();
        let weak = Rc::downgrade(self);
        let window = window.clone();
        glib::spawn_future_local(async move {
            let result = dialog.choose_future(Some(&window)).await;
            if let Some(editor) = weak.upgrade() {
                editor.confirming_close.set(false);
                if result == Ok(1) {
                    window.destroy();
                }
            }
        });
        glib::Propagation::Stop
    }

    fn load(self: &Rc<Self>) {
        self.busy.set(true);
        self.status.set_label(&self.tr.get("window-layouts-loading"));
        self.refresh_actions();
        let e = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = async {
                let bus = dbus::session().await.map_err(|err| dbus::message(&err))?;
                let remote = Remote::new(&bus, SERVICE, PATH);
                let reply = remote.call(INTERFACE, "GetTileLayouts", None).await
                    .map_err(|err| dbus::message(&err))?;
                let (json,) = reply.get::<(String,)>().ok_or_else(|| reply.type_().to_string())?;
                let layouts: Layouts = serde_json::from_str(&json).map_err(|err| err.to_string())?;
                layouts.validate()?;
                Ok::<_, String>((remote, layouts))
            }.await;
            let Some(e) = e.upgrade() else { return };
            e.busy.set(false);
            match result {
                Ok((remote, layouts)) => {
                    let mut draft = Draft {
                        remote, saved: layouts.clone(), preset: layouts.active_index(false), layouts,
                        zone: Vec::new(), divider: None, zones: Vec::new(), dividers: Vec::new(),
                    };
                    draft.rebuild();
                    e.draft.replace(Some(draft));
                    e.status.set_label("");
                    e.refresh_preset();
                }
                Err(error) => e.error("window-layouts-load-error", error),
            }
            e.refresh_actions();
        });
    }

    fn save(self: &Rc<Self>) {
        let (remote, layouts) = {
            let draft = self.draft.borrow();
            let Some(draft) = draft.as_ref() else { return };
            (draft.remote.clone(), draft.layouts.clone())
        };
        let json = match layouts.validate().map_err(str::to_owned)
            .and_then(|()| serde_json::to_string(&layouts).map_err(|err| err.to_string())) {
            Ok(json) => json,
            Err(error) => { self.error("window-layouts-save-error", error); return; }
        };
        self.busy.set(true);
        self.status.set_label(&self.tr.get("window-layouts-saving"));
        self.refresh_actions();
        let e = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = remote.call(INTERFACE, "SetTileLayouts", Some((json,).to_variant())).await;
            let Some(e) = e.upgrade() else { return };
            e.busy.set(false);
            match result {
                Ok(reply) if reply.type_() == glib::VariantTy::UNIT => {
                    e.draft.borrow_mut().as_mut().unwrap().saved = layouts;
                    e.status.set_label(&e.tr.get("window-layouts-saved"));
                }
                Ok(reply) => e.error("window-layouts-save-error", reply.type_().to_string()),
                Err(error) => e.error("window-layouts-save-error", dbus::message(&error)),
            }
            e.refresh_actions();
        });
    }

    fn error(&self, id: &str, error: String) {
        let mut args = FluentArgs::new();
        args.set("error", error);
        self.status.set_label(&self.tr.get_with(id, &args));
    }

    fn dirty(&self) -> bool {
        self.draft.borrow().as_ref().is_some_and(|draft| draft.layouts != draft.saved)
    }

    fn changed(&self) {
        if !self.name.text().trim().is_empty() { self.status.set_label(""); }
        self.refresh_actions();
    }

    fn display_name(&self, name: &str) -> String {
        match name {
            "@balanced" => self.tr.get("window-layouts-balanced"),
            "@wide" => self.tr.get("window-layouts-wide"),
            "@stacked" => self.tr.get("window-layouts-stacked"),
            name => name.to_owned(),
        }
    }

    fn reset_paths(&self, draft: &mut Draft) {
        self.drag.replace(None);
        draft.zone.clear();
        draft.divider = None;
    }

    fn edit_presets(&self, change: impl FnOnce(&mut Draft)) {
        {
            let mut draft = self.draft.borrow_mut();
            let draft = draft.as_mut().unwrap();
            change(draft);
            draft.rebuild();
        }
        self.refresh_preset();
    }

    fn move_preset(&self, step: isize) {
        self.edit_presets(|draft| {
            let to = draft.preset.saturating_add_signed(step).min(draft.layouts.presets().len() - 1);
            draft.layouts.move_to(draft.preset, to);
            draft.preset = to;
        });
    }

    fn edit_geometry(&self, topology: bool, change: impl FnOnce(&mut Draft) -> bool) {
        let changed = {
            let mut draft = self.draft.borrow_mut();
            let draft = draft.as_mut().unwrap();
            let changed = change(draft);
            if changed { draft.rebuild(); }
            changed
        };
        self.refresh_geometry(topology && changed);
        if changed { self.changed(); }
    }

    fn resize(&self, path: &[bool], ratio: i32) {
        self.edit_geometry(false, |draft| {
            let Some(divider) = draft.dividers.iter().find(|divider| divider.path == path) else { return false };
            draft.layouts.preset_mut(draft.preset).resize(path, ratio) != Some(divider.ratio)
        });
    }

    fn refresh_preset(&self) {
        self.refresh_names();
        self.refreshing.set(true);
        let name = {
            let draft = self.draft.borrow();
            let draft = draft.as_ref().unwrap();
            self.display_name(draft.layouts.presets()[draft.preset].name())
        };
        self.name.set_text(&name);
        self.refreshing.set(false);
        self.refresh_geometry(true);
        self.changed();
    }

    fn refresh_names(&self) {
        let draft = self.draft.borrow();
        let draft = draft.as_ref().unwrap();
        let names: Vec<_> = draft.layouts.presets().iter().map(|preset| self.display_name(preset.name())).collect();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        self.refreshing.set(true);
        self.names.splice(0, self.names.n_items(), &names);
        self.preset.set_selected(draft.preset as u32);
        for (portrait, choice) in [false, true].into_iter().zip(&self.defaults) {
            choice.set_selected(draft.layouts.active_index(portrait) as u32);
        }
        self.refreshing.set(false);
    }

    fn refresh_geometry(&self, refresh_lists: bool) {
        let draft = self.draft.borrow();
        let draft = draft.as_ref().unwrap();
        self.refreshing.set(true);
        if refresh_lists {
            let zones = labels(&self.tr, "window-layouts-zone-number", draft.zones.len());
            let dividers = labels(&self.tr, "window-layouts-divider-number", draft.dividers.len());
            update_list(&self.zone, &zones);
            update_list(&self.divider, &dividers);
        }
        let zone = draft.zones.iter().position(|zone| zone.path == draft.zone).unwrap();
        let divider = draft.dividers.iter().position(|divider| Some(&divider.path) == draft.divider.as_ref());
        self.zone.set_selected(zone as u32);
        self.divider.set_selected(divider.map_or(gtk::INVALID_LIST_POSITION, |i| i as u32));
        if let Some(divider) = divider {
            self.ratio.set_value(f64::from(draft.dividers[divider].ratio) * 100.0 / f64::from(UNIT));
        }
        let preset = &draft.layouts.presets()[draft.preset];
        for (button, axis) in self.split.iter().zip([Axis::LeftRight, Axis::TopBottom]) {
            button.set_sensitive(preset.can_split(&draft.zone, axis));
        }
        self.divider.set_sensitive(divider.is_some());
        self.ratio.set_sensitive(divider.is_some());
        self.merge.set_sensitive(draft.divider.as_ref().is_some_and(|path| preset.can_merge(path)));
        self.preview.queue_draw();
        self.refreshing.set(false);
    }

    fn refresh_actions(&self) {
        let draft = self.draft.borrow();
        let available = draft.is_some() && !self.busy.get();
        self.form.set_visible(draft.is_some());
        self.form.set_sensitive(available);
        self.retry.set_visible(draft.is_none() && !self.busy.get());
        self.save.set_sensitive(available && !self.name.text().trim().is_empty()
            && draft.as_ref().is_some_and(|draft| draft.layouts != draft.saved));
        if let Some(draft) = draft.as_ref() {
            let count = draft.layouts.presets().len();
            self.earlier.set_sensitive(draft.preset > 0);
            self.later.set_sensitive(draft.preset + 1 < count);
            self.delete.set_sensitive(count > 1);
        }
    }

    fn select_zone(&self, index: usize) {
        {
            let mut draft = self.draft.borrow_mut();
            let draft = draft.as_mut().unwrap();
            let Some(zone) = draft.zones.get(index) else { return };
            draft.zone.clone_from(&zone.path);
            draft.divider = zone.path.split_last().map(|(_, parent)| parent.to_vec());
        }
        self.refresh_geometry(false);
    }

    fn select_divider(&self, index: usize) {
        {
            let mut draft = self.draft.borrow_mut();
            let draft = draft.as_mut().unwrap();
            let Some(divider) = draft.dividers.get(index) else { return };
            draft.divider = Some(divider.path.clone());
        }
        self.refresh_geometry(false);
    }
}

fn labels(tr: &Translations, id: &str, count: usize) -> Vec<String> {
    (1..=count).map(|number| {
        let mut args = FluentArgs::new();
        args.set("number", number.to_string());
        tr.get_with(id, &args)
    }).collect()
}

fn update_list(choice: &gtk::DropDown, labels: &[String]) {
    let labels: Vec<_> = labels.iter().map(String::as_str).collect();
    choice.set_model(Some(&gtk::StringList::new(&labels)));
}

#[derive(Clone, Copy)]
struct Viewport {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Viewport {
    fn fit(width: i32, height: i32, portrait: bool) -> Self {
        let (w, h) = if portrait { (9.0, 16.0) } else { (16.0, 9.0) };
        let (width, height) = (f64::from(width), f64::from(height));
        let scale = ((width - 16.0) / w).min((height - 16.0) / h).max(0.0);
        Self { x: (width - w * scale) / 2.0, y: (height - h * scale) / 2.0, w: w * scale, h: h * scale }
    }

    fn project(self, rect: Rect) -> Self {
        let (sx, sy) = (self.w / f64::from(UNIT), self.h / f64::from(UNIT));
        Self { x: self.x + f64::from(rect.x) * sx, y: self.y + f64::from(rect.y) * sy,
            w: f64::from(rect.w) * sx, h: f64::from(rect.h) * sy }
    }

    fn center(self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    fn contains(self, x: f64, y: f64) -> bool {
        self.x <= x && x < self.x + self.w && self.y <= y && y < self.y + self.h
    }

    fn line(self, divider: &Divider) -> (f64, f64, f64, f64) {
        let rect = self.project(divider.rect);
        let position = f64::from(divider.position) / f64::from(UNIT);
        match divider.axis {
            Axis::LeftRight => {
                let x = self.x + self.w * position;
                (x, rect.y, x, rect.y + rect.h)
            }
            Axis::TopBottom => {
                let y = self.y + self.h * position;
                (rect.x, y, rect.x + rect.w, y)
            }
        }
    }
}

impl Editor {
    fn connect_preview(self: &Rc<Self>) {
        let e = self;
        self.preview.set_draw_func(glib::clone!(#[weak] e, move |_, ctx, width, height| {
            let draft = e.draft.borrow();
            let Some(draft) = draft.as_ref() else { return };
            let view = Viewport::fit(width, height, e.orientation.selected() == 1);
            draw_preview(ctx, view, draft);
        }));
        let gesture = gtk::GestureDrag::new();
        gesture.set_button(1);
        gesture.connect_drag_begin(glib::clone!(#[weak] e, move |gesture, x, y| {
            let view = Viewport::fit(e.preview.width(), e.preview.height(), e.orientation.selected() == 1);
            let (divider, zone) = {
                let draft = e.draft.borrow();
                let Some(draft) = draft.as_ref() else { return };
                let divider = draft.dividers.iter().enumerate().filter_map(|(i, divider)| {
                    let (x1, y1, x2, y2) = view.line(divider);
                    let distance = (x - x.clamp(x1, x2)).hypot(y - y.clamp(y1, y2));
                    (distance <= 9.0).then_some((i, divider, distance))
                }).min_by(|a, b| a.2.total_cmp(&b.2)).map(|(i, divider, _)| {
                    let rect = view.project(divider.rect);
                    let span = if divider.axis == Axis::LeftRight { rect.w } else { rect.h };
                    (i, Drag { path: divider.path.clone(), axis: divider.axis, ratio: divider.ratio, span })
                });
                let zone = draft.zones.iter().position(|zone| view.project(zone.rect).contains(x, y));
                (divider, zone)
            };
            if let Some((i, drag)) = divider {
                if drag.span <= 0.0 { return; }
                e.drag.replace(Some(drag));
                e.select_divider(i);
                gesture.set_state(gtk::EventSequenceState::Claimed);
            } else if let Some(index) = zone {
                e.select_zone(index);
            }
        }));
        gesture.connect_drag_update(glib::clone!(#[weak] e, move |_, dx, dy| {
            if let Some(drag) = e.drag.borrow().as_ref() {
                let delta = if drag.axis == Axis::LeftRight { dx } else { dy };
                let ratio = f64::from(drag.ratio) + delta * f64::from(UNIT) / drag.span;
                e.resize(&drag.path, ratio.round() as i32);
            }
        }));
        gesture.connect_drag_end(glib::clone!(#[weak] e, move |_, _, _| { e.drag.replace(None); }));
        gesture.connect_cancel(glib::clone!(#[weak] e, move |_, _| { e.drag.replace(None); }));
        self.preview.add_controller(gesture);
    }
}

fn draw_preview(ctx: &cairo::Context, view: Viewport, draft: &Draft) {
    ctx.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    for (i, zone) in draft.zones.iter().enumerate() {
        let rect = view.project(zone.rect);
        if zone.path == draft.zone { ctx.set_source_rgb(0.18, 0.36, 0.70); }
        else { ctx.set_source_rgb(0.14, 0.19, 0.29); }
        ctx.rectangle(rect.x, rect.y, rect.w, rect.h);
        let _ = ctx.fill();
        let (x, y) = rect.center();
        ctx.set_source_rgb(1.0, 1.0, 1.0);
        text(ctx, x, y, i + 1, 14.0);
    }
    for (i, divider) in draft.dividers.iter().enumerate() {
        let (x1, y1, x2, y2) = view.line(divider);
        let selected = Some(&divider.path) == draft.divider.as_ref();
        if selected { ctx.set_source_rgb(0.60, 0.95, 0.94); }
        else { ctx.set_source_rgb(0.77, 0.82, 0.89); }
        ctx.set_line_width(if selected { 3.0 } else { 1.0 });
        ctx.move_to(x1, y1);
        ctx.line_to(x2, y2);
        let _ = ctx.stroke();
        let (x, y) = ((x1 + x2) / 2.0, (y1 + y2) / 2.0);
        ctx.arc(x, y, 8.0, 0.0, std::f64::consts::TAU);
        let _ = ctx.fill();
        ctx.set_source_rgb(0.10, 0.13, 0.19);
        text(ctx, x, y, i + 1, 10.0);
    }
}

fn text(ctx: &cairo::Context, x: f64, y: f64, number: usize, size: f64) {
    ctx.set_font_size(size);
    let label = number.to_string();
    if let Ok(extents) = ctx.text_extents(&label) {
        ctx.move_to(x - extents.width() / 2.0 - extents.x_bearing(),
            y - extents.height() / 2.0 - extents.y_bearing());
        let _ = ctx.show_text(&label);
    }
}

// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared window-move placement intent, hit testing, and Shift ownership.

use bunt_layout::{Layouts, Preset, Rect, UNIT};
use smithay::{
    desktop::Window,
    utils::{Logical, Point, Rectangle, Serial, Size},
};

use crate::state::BuntState;

#[derive(Default)]
pub(crate) struct ZoneDrag {
    active: Option<ActiveDrag>,
    // A consumed Shift down owns its up even when the grab that took it has ended.
    shift: ShiftHolds,
}

struct ActiveDrag {
    id: Serial,
    window: Window,
    pointer: bool,
    at: Option<Point<f64, Logical>>,
    cancelled: bool,
    placement: Placement,
}

#[derive(Default)]
struct ShiftHolds([Option<(u32, Option<Serial>)>; 2]);

impl ShiftHolds {
    fn event(&mut self, code: u32, pressed: bool, owner: Option<Serial>) -> bool {
        if let Some(hold) = self.0.iter_mut().find(|hold| hold.is_some_and(|(key, _)| key == code)) {
            let consumed = hold.is_some_and(|(_, owner)| owner.is_some());
            if !pressed {
                *hold = None;
            }
            return consumed;
        }
        if pressed {
            let slot = self.0.iter_mut().find(|hold| hold.is_none()).expect("two Shift keys");
            *slot = Some((code, owner));
            return owner.is_some();
        }
        false
    }

    fn held_by(&self, id: Serial) -> bool {
        self.0.iter().flatten().any(|(_, owner)| *owner == Some(id))
    }
}

#[derive(Clone, Copy)]
enum Trigger {
    Touch,
    Pointer { shift: bool },
}

#[derive(Default)]
struct Placement {
    preview: ZonePreview,
    visible: bool,
    entered_rail: bool,
    zone_mode: bool,
    projected: Option<(Rectangle<i32, Logical>, Preset, Option<TileLimits>)>,
    specs: Vec<Rect>,
}

#[derive(Default)]
pub(crate) struct ZonePreview {
    pub(crate) origin: Point<i32, Logical>,
    pub(crate) entry: Option<Rectangle<i32, Logical>>,
    pub(crate) open: bool,
    pub(crate) zones: Vec<ProjectedZone>,
    pub(crate) highlighted: Option<usize>,
}

pub(crate) struct ProjectedZone {
    pub(crate) guide: Rectangle<i32, Logical>,
    pub(crate) target: Option<Rectangle<i32, Logical>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TileLimits {
    pub(crate) min: Size<i32, Logical>,
    pub(crate) max: Size<i32, Logical>,
}

impl TileLimits {
    pub(crate) fn resolve(
        self,
        usable: Rectangle<i32, Logical>,
        spec: Rect,
    ) -> Option<Rectangle<i32, Logical>> {
        let target = project_zone(usable, spec);
        self.fit(usable, spec, target)
    }

    fn fit(
        self,
        usable: Rectangle<i32, Logical>,
        spec: Rect,
        mut target: Rectangle<i32, Logical>,
    ) -> Option<Rectangle<i32, Logical>> {
        if target.size.is_empty() {
            return None;
        }
        if target.size.w < self.min.w {
            let left = spec.x == 0;
            let right = spec.x + spec.w == UNIT;
            // An edge tile may grow inward, but must still fit the output.
            if left == right || self.min.w > usable.size.w {
                return None;
            }
            if right {
                target.loc.x -= self.min.w - target.size.w;
            }
            target.size.w = self.min.w;
        }
        (target.size.h >= self.min.h
            && (self.max.w == 0 || target.size.w <= self.max.w)
            && (self.max.h == 0 || target.size.h <= self.max.h))
            .then_some(target)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropTarget {
    Free,
    Edge,
    Zone(Rect),
}

pub(crate) struct ZoneDrop {
    at: Point<f64, Logical>,
    target: DropTarget,
}

impl ZoneDrop {
    pub(crate) fn place(self, data: &mut BuntState, window: &Window) {
        match self.target {
            DropTarget::Free => {}
            DropTarget::Edge => data.snap_dragged_window(window, self.at),
            DropTarget::Zone(spec) => {
                data.place_tile_zone(window, self.at, spec);
            }
        }
    }
}

impl Placement {
    fn update(
        &mut self,
        at: Point<f64, Logical>,
        area: Option<(Rectangle<i32, Logical>, bool)>,
        layouts: &Layouts,
        trigger: Trigger,
        limits: impl FnOnce() -> Option<TileLimits>,
    ) -> bool {
        let shift = matches!(trigger, Trigger::Pointer { shift: true });
        let Some((area, portrait)) = area else {
            self.zone_mode = shift || self.entered_rail;
            return std::mem::take(&mut self.visible);
        };
        let entry = matches!(trigger, Trigger::Touch).then(|| entry_rail(area));
        let top_snap = at.y <= f64::from(area.loc.y) + crate::grabs::SNAP_TOP_BAND;
        let in_rail = !top_snap && entry.is_some_and(|rail| rail.to_f64().contains(at));
        // A straight touch drag through the rail to the legacy top edge still maximizes.
        self.entered_rail = !top_snap && (self.entered_rail || in_rail);
        let open = shift || self.entered_rail;
        self.zone_mode = open;
        if !area.to_f64().contains(at) || (!open && entry.is_none()) {
            return std::mem::take(&mut self.visible);
        }
        let mut changed = !self.visible;
        self.visible = true;
        changed |= self.preview.origin != area.loc
            || self.preview.entry != entry
            || self.preview.open != open;
        if open {
            let preset = layouts.active(portrait);
            let limits = limits();
            let projection_changed = match &mut self.projected {
                Some((old_area, old_preset, old_limits)) if old_preset == preset => {
                    let changed = *old_area != area || *old_limits != limits;
                    if changed {
                        *old_area = area;
                        *old_limits = limits;
                    }
                    changed
                }
                _ => {
                    self.specs = preset.zones();
                    self.projected = Some((area, preset.clone(), limits));
                    true
                }
            };
            if !self.preview.open || projection_changed {
                self.preview.zones.clear();
                self.preview.zones.extend(self.specs.iter().map(|&spec| {
                    let guide = project_zone(area, spec);
                    ProjectedZone {
                        guide,
                        target: limits.and_then(|limits| limits.fit(area, spec, guide)),
                    }
                }));
                changed = true;
            }
        } else {
            self.preview.zones.clear();
        }
        let highlighted = if open && !in_rail {
            self.preview
                .zones
                .iter()
                // Expanded targets may overlap; only the original zones select a target.
                .position(|zone| zone.target.is_some() && zone.guide.to_f64().contains(at))
        } else {
            None
        };
        changed |= self.preview.highlighted != highlighted;
        self.preview.origin = area.loc;
        self.preview.entry = entry;
        self.preview.open = open;
        self.preview.highlighted = highlighted;
        changed
    }

    fn drop_target(&self, cancelled: bool) -> DropTarget {
        if cancelled {
            DropTarget::Free
        } else if self.visible && let Some(i) = self.preview.highlighted {
            DropTarget::Zone(self.specs[i])
        } else if self.zone_mode {
            DropTarget::Free
        } else {
            DropTarget::Edge
        }
    }
}

// Leave the original maximize strip just below the menu bar unobstructed.
fn entry_rail(area: Rectangle<i32, Logical>) -> Rectangle<i32, Logical> {
    const TOP_GAP: i32 = 12;
    let width = (area.size.w / 3).clamp(1, 400);
    let height = (area.size.h - TOP_GAP).clamp(0, 48);
    Rectangle::new(
        (area.loc.x + (area.size.w - width) / 2, area.loc.y + TOP_GAP).into(),
        (width, height).into(),
    )
}

fn project_zone(area: Rectangle<i32, Logical>, spec: Rect) -> Rectangle<i32, Logical> {
    // Scale shared boundaries, not widths, so odd-sized outputs have no gaps.
    let scale = |edge, extent| (i64::from(edge) * i64::from(extent) / i64::from(UNIT)) as i32;
    let x = scale(spec.x, area.size.w);
    let y = scale(spec.y, area.size.h);
    let right = scale(spec.x + spec.w, area.size.w);
    let bottom = scale(spec.y + spec.h, area.size.h);
    Rectangle::new(
        (area.loc.x + x, area.loc.y + y).into(),
        (right - x, bottom - y).into(),
    )
}

impl ZoneDrag {
    pub(crate) fn preview(&self) -> Option<&ZonePreview> {
        self.active.as_ref().and_then(|active| {
            (!active.cancelled && active.placement.visible).then_some(&active.placement.preview)
        })
    }
}

impl BuntState {
    pub(crate) fn begin_zone_drag(&mut self, id: Serial, window: Window, pointer: bool) {
        if self.zone_drag.preview().is_some() {
            self.queue_redraw_all();
        }
        self.zone_drag.active = Some(ActiveDrag {
            id,
            window,
            pointer,
            at: None,
            cancelled: false,
            placement: Placement::default(),
        });
    }

    pub(crate) fn handle_zone_shift(&mut self, code: u32, pressed: bool) -> bool {
        let active = self.zone_drag.active.as_ref();
        let owner = active
            .filter(|drag| drag.pointer && !drag.cancelled)
            .map(|drag| drag.id);
        let consumed = self.zone_drag.shift.event(code, pressed, owner);
        if consumed && let Some(drag) = active {
            self.refresh_zone_drag(drag.id);
        }
        consumed
    }

    pub(crate) fn cancel_zone_drag(&mut self) {
        let had_preview = self.zone_drag.preview().is_some();
        if let Some(drag) = &mut self.zone_drag.active {
            drag.cancelled = true;
        }
        if had_preview {
            self.queue_redraw_all();
        }
    }

    pub(crate) fn move_zone_drag(
        &mut self,
        id: Serial,
        at: Point<f64, Logical>,
        passed_threshold: bool,
    ) -> bool {
        let Some(drag) = self
            .zone_drag
            .active
            .as_mut()
            .filter(|drag| drag.id == id && !drag.cancelled)
        else {
            return false;
        };
        if passed_threshold || drag.at.is_some() {
            drag.at = Some(at);
            self.refresh_zone_drag(id);
        }
        true
    }

    fn refresh_zone_drag(&mut self, id: Serial) {
        let Some(drag) = self.zone_drag.active.as_ref().filter(|drag| drag.id == id && !drag.cancelled) else {
            return;
        };
        let Some(at) = drag.at else { return };
        let trigger = if drag.pointer {
            Trigger::Pointer { shift: self.zone_drag.shift.held_by(id) }
        } else {
            Trigger::Touch
        };
        let area = if matches!(trigger, Trigger::Pointer { shift: false }) {
            None
        } else {
            self.tile_zone_work_area(at)
        };
        let drag = self.zone_drag.active.as_mut().unwrap();
        if drag.placement.update(
            at,
            area,
            &self.tile_layouts,
            trigger,
            || Self::tile_limits(&drag.window),
        ) {
            self.queue_redraw_all();
        }
    }

    pub(crate) fn zone_drop(&mut self, id: Serial) -> Option<ZoneDrop> {
        self.refresh_zone_drag(id);
        let drag = self.zone_drag.active.as_ref().filter(|drag| drag.id == id)?;
        Some(ZoneDrop {
            at: drag.at?,
            target: drag.placement.drop_target(drag.cancelled),
        })
    }

    pub(crate) fn end_zone_drag(&mut self, id: Serial) {
        if self
            .zone_drag
            .active
            .as_ref()
            .is_some_and(|drag| drag.id == id)
        {
            let had_preview = self.zone_drag.preview().is_some();
            self.zone_drag.active = None;
            if had_preview {
                self.queue_redraw_all();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 28).into(), (1001, 692).into())
    }

    const SHIFT: Trigger = Trigger::Pointer { shift: true };
    const POINTER: Trigger = Trigger::Pointer { shift: false };

    fn move_at(placement: &mut Placement, at: (f64, f64), trigger: Trigger, fit: bool) {
        let layouts = Layouts::default();
        placement.update(at.into(), Some((area(), false)), &layouts, trigger, || fit.then(TileLimits::default));
    }

    #[test]
    fn half_tiles_expand_to_the_client_minimum_without_losing_the_assigned_edge() {
        let usable = Rectangle::new((20, 28).into(), (1472, 860).into());
        let limits = TileLimits { min: (800, 600).into(), ..Default::default() };
        assert_eq!(
            limits.resolve(usable, crate::shortcuts::TileAction::LEFT),
            Some(Rectangle::new((20, 28).into(), (800, 860).into())),
        );
        assert_eq!(
            limits.resolve(usable, crate::shortcuts::TileAction::RIGHT),
            Some(Rectangle::new((692, 28).into(), (800, 860).into())),
        );
        let narrow = crate::shortcuts::TileAction::RightNarrow.rectangle(None).unwrap();
        assert_eq!(
            limits.resolve(usable, narrow),
            Some(Rectangle::new((692, 28).into(), (800, 860).into())),
        );
    }

    #[test]
    fn minimum_width_does_not_extend_into_another_output_or_change_other_limits() {
        let usable = Rectangle::new((20, 28).into(), (1472, 860).into());
        let half = crate::shortcuts::TileAction::RIGHT;
        let top = crate::shortcuts::TileAction::Top.rectangle(None).unwrap();
        let limits = TileLimits { min: (800, 600).into(), ..Default::default() };
        assert_eq!(limits.resolve(usable, top), None);
        let internal = Rect { x: 250, y: 0, w: 500, h: UNIT };
        assert_eq!(limits.resolve(usable, internal), None);
        let too_wide = TileLimits { min: (1473, 600).into(), ..limits };
        assert_eq!(too_wide.resolve(usable, half), None);
        let too_short = TileLimits { max: (0, 700).into(), ..limits };
        assert_eq!(too_short.resolve(usable, half), None);
    }

    #[test]
    fn overlapping_preview_keeps_left_and_right_drop_targets_independently_selectable() {
        let layouts = Layouts::default();
        let mut placement = Placement::default();
        let limits = TileLimits { min: (800, 600).into(), ..Default::default() };
        for (x, spec, target_x) in [
            (400.0, crate::shortcuts::TileAction::LEFT, 0),
            (600.0, crate::shortcuts::TileAction::RIGHT, 201),
        ] {
            placement.update((x, 300.0).into(), Some((area(), false)), &layouts, SHIFT, || Some(limits));
            assert_eq!(placement.drop_target(false), DropTarget::Zone(spec));
            let highlighted = &placement.preview.zones[placement.preview.highlighted.unwrap()];
            assert_eq!(
                highlighted.target,
                Some(Rectangle::new((target_x, 28).into(), (800, 692).into())),
            );
        }
    }

    #[test]
    fn free_drag_does_not_open_and_preserves_legacy_edge_decisions() {
        let mut placement = Placement::default();
        move_at(&mut placement, (500.0, 300.0), Trigger::Touch, true);
        assert!(!placement.preview.open);
        assert_eq!(placement.drop_target(false), DropTarget::Edge);
        move_at(&mut placement, (500.0, 60.0), Trigger::Touch, true);
        assert!(placement.preview.open);
        for point in [(500.0, 32.0), (500.0, 20.0)] {
            move_at(&mut placement, point, Trigger::Touch, true);
            assert!(!placement.zone_mode);
            assert_eq!(placement.drop_target(false), DropTarget::Edge);
        }
        assert_eq!(placement.drop_target(true), DropTarget::Free);
    }

    #[test]
    fn pointer_drag_through_the_touch_entry_does_not_open_zones() {
        let mut placement = Placement::default();
        move_at(&mut placement, (500.0, 60.0), POINTER, true);
        assert!(!placement.visible);
        assert_eq!(placement.drop_target(false), DropTarget::Edge);
        move_at(&mut placement, (500.0, 60.0), SHIFT, true);
        assert!(placement.visible);
        assert!(matches!(placement.drop_target(false), DropTarget::Zone(_)));
    }

    #[test]
    fn rail_arms_placement_but_never_takes_the_drop() {
        let mut placement = Placement::default();
        move_at(&mut placement, (500.0, 60.0), Trigger::Touch, true);
        assert!(placement.preview.open);
        assert_eq!(placement.drop_target(false), DropTarget::Free);
        move_at(&mut placement, (200.0, 300.0), Trigger::Touch, true);
        let DropTarget::Zone(spec) = placement.drop_target(false) else {
            panic!("drop on a real zone did not select its geometry");
        };
        assert!(project_zone(area(), spec).to_f64().contains((200.0, 300.0)));
        assert_eq!(placement.drop_target(true), DropTarget::Free);
        move_at(&mut placement, (1001.0, 300.0), Trigger::Touch, true);
        assert_eq!(placement.drop_target(false), DropTarget::Free);
    }

    #[test]
    fn shift_drop_on_unavailable_zone_never_uses_legacy_edges() {
        let mut placement = Placement::default();
        move_at(&mut placement, (4.0, 300.0), SHIFT, false);
        assert!(placement.visible);
        assert_eq!(placement.drop_target(false), DropTarget::Free);
        move_at(&mut placement, (4.0, 300.0), POINTER, true);
        assert!(!placement.visible);
        assert_eq!(placement.drop_target(false), DropTarget::Edge);
    }

    #[test]
    fn changed_client_limits_update_the_preview_without_moving_the_pointer() {
        let layouts = Layouts::default();
        let mut placement = Placement::default();
        let at = (200.0, 300.0).into();
        placement.update(at, Some((area(), false)), &layouts, SHIFT, || Some(TileLimits::default()));
        let drop = placement.drop_target(false);
        assert!(matches!(drop, DropTarget::Zone(_)));
        assert!(!placement.update(at, Some((area(), false)), &layouts, SHIFT, || Some(TileLimits::default())));
        assert_eq!(placement.drop_target(false), drop);
        let limits = TileLimits { min: (0, 700).into(), ..Default::default() };
        assert!(placement.update(at, Some((area(), false)), &layouts, SHIFT, || Some(limits)));
        assert_eq!(placement.drop_target(false), DropTarget::Free);
        let larger = Rectangle::new(area().loc, (1001, 750).into());
        placement.update(at, Some((larger, false)), &layouts, SHIFT, || Some(limits));
        assert_eq!(placement.drop_target(false), drop);
    }

    #[test]
    fn changing_only_the_active_preset_replaces_the_drop_geometry() {
        let mut layouts = Layouts::default();
        let mut placement = Placement::default();
        let at = (600.0, 300.0).into();
        let limits = || Some(TileLimits::default());
        placement.update(at, Some((area(), false)), &layouts, SHIFT, limits);
        let balanced = placement.drop_target(false);
        assert!(matches!(balanced, DropTarget::Zone(_)));

        assert!(layouts.set_active(true, 1));
        assert!(!placement.update(at, Some((area(), false)), &layouts, SHIFT, limits));
        assert_eq!(placement.drop_target(false), balanced);

        assert!(layouts.set_active(false, 1));
        placement.update(at, Some((area(), false)), &layouts, SHIFT, limits);
        let wide = placement.drop_target(false);
        assert!(matches!(wide, DropTarget::Zone(_)));
        assert_ne!(wide, balanced);
    }

    #[test]
    fn portrait_default_and_osk_use_only_the_visible_work_area() {
        let layouts = Layouts::default();
        let portrait = Rectangle::new((0, 28).into(), (651, 1001).into());
        let with_osk = Rectangle::new(portrait.loc, (651, 540).into());
        let mut placement = Placement::default();
        let at = (40.0, 460.0).into();

        let limits = || Some(TileLimits::default());
        placement.update(at, Some((portrait, true)), &layouts, SHIFT, limits);
        let DropTarget::Zone(spec) = placement.drop_target(false) else {
            panic!("portrait preset did not select a zone");
        };
        assert_eq!(
            project_zone(portrait, spec),
            Rectangle::new(portrait.loc, (651, 500).into()),
        );

        placement.update(at, Some((with_osk, true)), &layouts, SHIFT, limits);
        let DropTarget::Zone(spec) = placement.drop_target(false) else {
            panic!("the smaller work area lost its zones");
        };
        assert_eq!(
            project_zone(with_osk, spec),
            Rectangle::new((0, 298).into(), (651, 270).into()),
        );
        placement.update((40.0, 810.0).into(), Some((with_osk, true)), &layouts, SHIFT, limits);
        assert_eq!(placement.drop_target(false), DropTarget::Free);
    }

    #[test]
    fn shift_releases_remain_paired_across_grabs() {
        let old = Serial::from(10);
        let next = Serial::from(11);
        let mut holds = ShiftHolds::default();
        assert!(!holds.event(50, true, None));
        assert!(!holds.event(50, true, Some(old)));
        assert!(!holds.held_by(old));
        assert!(!holds.event(50, false, Some(old)));
        assert!(holds.event(50, true, Some(old)));
        assert!(holds.event(62, true, Some(old)));
        assert!(holds.event(50, false, None));
        assert!(holds.held_by(old));
        assert!(!holds.held_by(next));
        assert!(holds.event(62, false, Some(next)));
        assert!(!holds.held_by(old));
    }
}

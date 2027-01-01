// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Rectangular partitions shared by the compositor and the layout editor.

use serde::{Deserialize, Serialize};

pub const UNIT: i32 = 1000;
const MIN_ZONE: i32 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

const CANVAS: Rect = Rect { x: 0, y: 0, w: UNIT, h: UNIT };

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    LeftRight,
    TopBottom,
}

impl Rect {
    fn partition(self, axis: Axis, ratio: i32) -> [Self; 2] {
        match axis {
            Axis::LeftRight => {
                let w = self.w * ratio / UNIT;
                [Self { w, ..self }, Self { x: self.x + w, w: self.w - w, ..self }]
            }
            Axis::TopBottom => {
                let h = self.h * ratio / UNIT;
                [Self { h, ..self }, Self { y: self.y + h, h: self.h - h, ..self }]
            }
        }
    }
}

/// Paths start at the root (empty path) and use `false` for the left/top child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone {
    pub path: Vec<bool>,
    pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divider {
    pub path: Vec<bool>,
    pub rect: Rect,
    pub axis: Axis,
    pub ratio: i32,
    /// The cut on `axis`, in canvas coordinates.
    pub position: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Node {
    Zone,
    Split { axis: Axis, ratio: i32, first: Box<Node>, second: Box<Node> },
}

impl Node {
    fn split(axis: Axis, ratio: i32) -> Self {
        Self::Split { axis, ratio, first: Box::new(Self::Zone), second: Box::new(Self::Zone) }
    }

    fn validate(&self, rect: Rect) -> Result<(), &'static str> {
        if rect.w < MIN_ZONE || rect.h < MIN_ZONE {
            return Err("Window layout zones are too small");
        }
        if let Self::Split { axis, ratio, first, second } = self {
            if !(1..UNIT).contains(ratio) {
                return Err("Window layout divider ratio is out of range");
            }
            let [a, b] = rect.partition(*axis, *ratio);
            first.validate(a)?;
            second.validate(b)?;
        }
        Ok(())
    }

    fn at(&self, mut rect: Rect, path: &[bool]) -> Option<(&Self, Rect)> {
        let mut node = self;
        for &side in path {
            let Self::Split { axis, ratio, first, second } = node else { return None };
            rect = rect.partition(*axis, *ratio)[usize::from(side)];
            node = if side { second } else { first };
        }
        Some((node, rect))
    }

    fn at_mut(&mut self, path: &[bool]) -> Option<&mut Self> {
        let mut node = self;
        for &side in path {
            let Self::Split { first, second, .. } = node else { return None };
            node = if side { second } else { first };
        }
        Some(node)
    }

    fn visit(&self, rect: Rect, visit: &mut impl FnMut(&Self, Rect, &[bool]), path: &mut Vec<bool>) {
        visit(self, rect, path);
        if let Self::Split { axis, ratio, first, second } = self {
            let [a, b] = rect.partition(*axis, *ratio);
            path.push(false);
            first.visit(a, visit, path);
            *path.last_mut().unwrap() = true;
            second.visit(b, visit, path);
            path.pop();
        }
    }

    fn zones(&self, rect: Rect, zones: &mut Vec<Rect>) {
        match self {
            Self::Zone => zones.push(rect),
            Self::Split { axis, ratio, first, second } => {
                let [a, b] = rect.partition(*axis, *ratio);
                first.zones(a, zones);
                second.zones(b, zones);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    name: String,
    root: Node,
}

impl Preset {
    fn built_in(name: &str, axis: Axis, ratio: i32) -> Self {
        Self { name: name.to_owned(), root: Node::split(axis, ratio) }
    }

    /// The three built-in names are localization keys, not locale-specific strings.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Non-overlapping, gap-free zones in reading order, sorted by top edge then left edge.
    /// Call on a preset from a validated layout set.
    pub fn zones(&self) -> Vec<Rect> {
        let mut zones = Vec::new();
        self.root.zones(CANVAS, &mut zones);
        zones.sort_unstable_by_key(|zone| (zone.y, zone.x));
        zones
    }

    /// Editor geometry, with stable tree paths and zones in the same order as `zones()`.
    pub fn partitions(&self) -> (Vec<Zone>, Vec<Divider>) {
        let mut zones = Vec::new();
        let mut dividers = Vec::new();
        self.root.visit(CANVAS, &mut |node, rect, path| match node {
            Node::Zone => zones.push(Zone { rect, path: path.to_vec() }),
            Node::Split { axis, ratio, .. } => {
                let [_, second] = rect.partition(*axis, *ratio);
                let position = match axis {
                    Axis::LeftRight => second.x,
                    Axis::TopBottom => second.y,
                };
                dividers.push(Divider { rect, path: path.to_vec(), axis: *axis, ratio: *ratio, position });
            }
        }, &mut Vec::new());
        zones.sort_unstable_by_key(|zone| (zone.rect.y, zone.rect.x));
        (zones, dividers)
    }

    pub fn can_split(&self, path: &[bool], axis: Axis) -> bool {
        self.root.at(CANVAS, path).is_some_and(|(node, rect)| {
            matches!(node, Node::Zone) && match axis {
                Axis::LeftRight => rect.w >= MIN_ZONE * 2,
                Axis::TopBottom => rect.h >= MIN_ZONE * 2,
            }
        })
    }

    pub fn split(&mut self, path: &[bool], axis: Axis) -> bool {
        if !self.can_split(path, axis) {
            return false;
        }
        *self.root.at_mut(path).unwrap() = Node::split(axis, UNIT / 2);
        true
    }

    pub fn can_merge(&self, path: &[bool]) -> bool {
        self.root.at(CANVAS, path).is_some_and(|(node, _)| {
            matches!(node, Node::Split { first, second, .. }
                if matches!(**first, Node::Zone) && matches!(**second, Node::Zone))
        })
    }

    /// Merge two sibling zones at the selected divider.
    pub fn merge(&mut self, path: &[bool]) -> bool {
        if !self.can_merge(path) {
            return false;
        }
        *self.root.at_mut(path).unwrap() = Node::Zone;
        true
    }

    /// Move a divider towards `requested`, clamping before any descendant becomes too small.
    /// Returns the applied ratio, or `None` if the path does not designate a divider.
    pub fn resize(&mut self, path: &[bool], requested: i32) -> Option<i32> {
        let (node, rect) = self.root.at(CANVAS, path)?;
        let Node::Split { axis, ratio, first, second } = node else { return None };
        let requested = requested.clamp(1, UNIT - 1);
        let current = *ratio;
        let fits = |ratio| {
            let [a, b] = rect.partition(*axis, ratio);
            first.validate(a).is_ok() && second.validate(b).is_ok()
        };
        // Descendant sizes on the split axis vary monotonically with each branch's size.
        let applied = if fits(requested) {
            requested
        } else {
            let mut good = current;
            let mut bad = requested;
            while (good - bad).abs() > 1 {
                let mid = (good + bad) / 2;
                if fits(mid) { good = mid } else { bad = mid }
            }
            good
        };
        let Node::Split { ratio, .. } = self.root.at_mut(path).unwrap() else { unreachable!() };
        *ratio = applied;
        Some(applied)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layouts {
    presets: Vec<Preset>,
    landscape: usize,
    portrait: usize,
}

impl Default for Layouts {
    fn default() -> Self {
        Self {
            presets: vec![
                Preset::built_in("@balanced", Axis::LeftRight, UNIT / 2),
                Preset::built_in("@wide", Axis::LeftRight, (2 * UNIT + 1) / 3),
                Preset::built_in("@stacked", Axis::TopBottom, UNIT / 2),
            ],
            landscape: 0,
            portrait: 2,
        }
    }
}

impl Layouts {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.landscape >= self.presets.len() || self.portrait >= self.presets.len() {
            return Err("Window layout defaults must reference existing presets");
        }
        for preset in &self.presets {
            if preset.name.trim().is_empty() {
                return Err("Window layout preset names cannot be blank");
            }
            preset.root.validate(CANVAS)?;
        }
        Ok(())
    }

    pub fn active(&self, portrait: bool) -> &Preset {
        &self.presets[self.active_index(portrait)]
    }

    pub fn active_index(&self, portrait: bool) -> usize {
        if portrait { self.portrait } else { self.landscape }
    }

    pub fn set_active(&mut self, portrait: bool, index: usize) -> bool {
        if index >= self.presets.len() {
            return false;
        }
        *if portrait { &mut self.portrait } else { &mut self.landscape } = index;
        true
    }

    pub fn presets(&self) -> &[Preset] {
        &self.presets
    }

    pub fn preset_mut(&mut self, index: usize) -> &mut Preset {
        &mut self.presets[index]
    }

    pub fn rename(&mut self, index: usize, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || self.presets[index].name == name {
            return false;
        }
        self.presets[index].name = name.to_owned();
        true
    }

    pub fn duplicate(&mut self, index: usize, name: &str) -> usize {
        let mut copy = self.presets[index].clone();
        if !name.trim().is_empty() {
            copy.name = name.trim().to_owned();
        }
        self.presets.push(copy);
        self.presets.len() - 1
    }

    pub fn move_to(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        let preset = self.presets.remove(from);
        self.presets.insert(to, preset);
        for index in [&mut self.landscape, &mut self.portrait] {
            if *index == from {
                *index = to;
            } else if from < *index && *index <= to {
                *index -= 1;
            } else if to <= *index && *index < from {
                *index += 1;
            }
        }
    }

    /// A deleted default uses the next preset (or the preceding one at the end).
    pub fn remove(&mut self, index: usize) -> bool {
        if self.presets.len() == 1 || index >= self.presets.len() {
            return false;
        }
        self.presets.remove(index);
        for active in [&mut self.landscape, &mut self.portrait] {
            if *active > index {
                *active -= 1;
            } else if *active == index {
                *active = index.min(self.presets.len() - 1);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_ratios_and_orientation_indices_after_deserialization() {
        let mut encoded = serde_json::to_value(Layouts::default()).unwrap();
        encoded["presets"][0]["root"]["split"]["ratio"] = i32::MAX.into();
        let layouts: Layouts = serde_json::from_value(encoded.clone()).unwrap();
        assert!(layouts.validate().is_err());
        encoded["presets"][0]["root"]["split"]["ratio"] = 10.into();
        let layouts: Layouts = serde_json::from_value(encoded.clone()).unwrap();
        assert!(layouts.validate().is_err());
        encoded["presets"][0]["root"]["split"]["ratio"] = 500.into();
        encoded["portrait"] = 3.into();
        let layouts: Layouts = serde_json::from_value(encoded).unwrap();
        assert!(layouts.validate().is_err());
    }

    #[test]
    fn tiny_nested_zones_clamp_drag_and_cannot_be_split_further_on_that_axis() {
        let mut layouts = Layouts::default();
        let preset = layouts.preset_mut(0);
        assert!(preset.split(&[false], Axis::LeftRight));
        assert_eq!(preset.resize(&[], 1), Some(160));
        assert_eq!(preset.zones().iter().map(|r| r.w).collect::<Vec<_>>(), [80, 80, 840]);
        assert!(!preset.split(&[false, true], Axis::LeftRight));
        assert!(preset.split(&[false, true], Axis::TopBottom));
        assert!(!preset.merge(&[]));
        assert!(layouts.validate().is_ok());
    }

    #[test]
    fn odd_mixed_partitions_cover_canvas_without_gaps_or_overlaps() {
        let mut layouts = Layouts::default();
        let preset = layouts.preset_mut(0);
        preset.resize(&[], 667);
        assert!(preset.split(&[false], Axis::TopBottom));
        preset.resize(&[false], 431);
        assert!(preset.split(&[false, true], Axis::LeftRight));
        let zones = preset.zones();
        assert_eq!(zones.iter().map(|r| (r.x, r.y, r.w, r.h)).collect::<Vec<_>>(), [
            (0, 0, 667, 431), (667, 0, 333, UNIT), (0, 431, 333, 569), (333, 431, 334, 569),
        ]);
        assert!(preset.merge(&[false, true]));
        assert_eq!(preset.zones()[2], Rect { x: 0, y: 431, w: 667, h: 569 });
    }

    #[test]
    fn presets_and_orientation_selections_round_trip() {
        let mut layouts = Layouts::default();
        assert_eq!(layouts.active(false).zones()[1].x, 500);
        assert_eq!(layouts.presets()[1].zones()[1].x, 667);
        assert_eq!(layouts.active(true).zones()[1].y, 500);
        let copy = layouts.duplicate(0, "Portrait custom");
        assert!(layouts.preset_mut(copy).merge(&[]));
        layouts.set_active(true, copy);
        layouts.move_to(copy, 0);
        let loaded: Layouts = serde_json::from_str(&serde_json::to_string(&layouts).unwrap()).unwrap();
        assert_eq!(loaded.validate(), Ok(()));
        assert_eq!(loaded.active(true).zones(), [CANVAS]);
        assert_eq!(loaded.active(false).zones()[1].x, 500);
    }

    #[test]
    fn removing_presets_reassigns_only_deleted_defaults_and_preserves_the_last_preset() {
        let mut layouts = Layouts::default();
        assert!(layouts.remove(0));
        assert_eq!(layouts.active(false).name(), "@wide");
        assert_eq!(layouts.active(true).name(), "@stacked");
        assert!(layouts.remove(1));
        assert_eq!(layouts.active(true).name(), "@wide");
        assert!(!layouts.remove(0));
        assert_eq!(layouts.validate(), Ok(()));
    }
}

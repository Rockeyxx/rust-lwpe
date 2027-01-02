//! Which screens show which wallpaper: monitor keys, display modes, and groups of screens sharing one picture.

use crate::split::Split;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub const FLIP_LIMITATION_MSG: &str = "At least one display must be the source display and cannot be flipped.";

/// One logical display region derived from a physical Wayland output.
/// An unsplit output produces one `Region` with no split, keeping its physical name, key, and id.
#[derive(Clone, Debug, PartialEq)]
pub struct Region {
    pub output_id: u32,
    pub index: usize,
    pub split: Split,
    pub info: ScreenInfo,
    pub key: String,
    pub physical_key: String,
    pub physical_plain: String,
    pub physical_name: String,
}

impl Region {
    /// Its exact `[x, y, w, h]` on an output of `extent`.
    pub fn rect(&self, extent: [u32; 2]) -> [u32; 4] {
        self.split.rect(self.index, extent)
    }

    pub fn plain_key(&self) -> String {
        if self.split.is_active() {
            format!("{}#{}", self.physical_plain, self.index + 1)
        } else {
            self.physical_plain.clone()
        }
    }

    pub fn suffixed_key(&self) -> String {
        if self.split.is_active() {
            format!("{} ({})#{}", self.physical_plain, self.physical_name, self.index + 1)
        } else {
            format!("{} ({})", self.physical_plain, self.physical_name)
        }
    }

    pub fn lookup_in<'a, T>(&self, map: &'a HashMap<String, T>) -> Option<&'a T> {
        let plain = self.plain_key();
        let suffixed = self.suffixed_key();
        map.get(&self.key).or_else(|| map.get(&plain)).or_else(|| map.get(&suffixed))
    }

    pub fn remove_aliases_from<T>(&self, map: &mut HashMap<String, T>) {
        for alias in [self.plain_key(), self.suffixed_key()] {
            if alias != self.key {
                map.remove(&alias);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScreenInfo {
    pub id: u32,
    pub name: String,
    pub make: String,
    pub model: String,
    pub pos: [i32; 2],
    pub size: [i32; 2],
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Own,
    Duplicate(String),
    Extend(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub anchor_key: String,
    pub members: Vec<(u32, [f32; 4])>,
    pub picture: [u32; 2],
    pub shared: bool,
    /// The members one picture is spread over: the anchor, then the screens that extend it. The others mirror.
    pub span: Vec<u32>,
}

pub fn parse_displays(v: &Value) -> HashMap<String, Mode> {
    let Some(m) = v.as_object() else { return HashMap::new() };
    m.iter()
        .filter_map(|(k, e)| {
            let of = e.get("of").and_then(Value::as_str).map(str::to_string);
            let mode = match (e.get("mode").and_then(Value::as_str)?, of) {
                ("own", _) => Mode::Own,
                ("duplicate", Some(o)) => Mode::Duplicate(o),
                ("extend", Some(o)) => Mode::Extend(o),
                _ => return None,
            };
            Some((k.clone(), mode))
        })
        .collect()
}

/// Reads per-display horizontal flip flags for `duplicate` (clone) entries.
pub fn parse_flips(v: &Value) -> HashMap<String, bool> {
    let Some(m) = v.as_object() else { return HashMap::new() };
    m.iter()
        .filter_map(|(k, e)| {
            let mode = e.get("mode").and_then(Value::as_str);
            let flip = e.get("flip").and_then(Value::as_bool)?;
            (mode == Some("duplicate") && flip).then(|| (k.clone(), true))
        })
        .collect()
}

/// Reads per-display mute flags from `displays` entries.
pub fn parse_muted(v: &Value) -> HashMap<String, bool> {
    let Some(m) = v.as_object() else { return HashMap::new() };
    m.iter()
        .filter_map(|(k, e)| {
            let muted = e.get("muted").and_then(Value::as_bool)?;
            muted.then(|| (k.clone(), true))
        })
        .collect()
}

/// Reads active per-monitor splits from `displays` entries.
pub fn parse_splits(v: &Value) -> HashMap<String, Split> {
    let Some(m) = v.as_object() else { return HashMap::new() };
    m.iter()
        .filter_map(|(k, e)| Some((k.clone(), Split::from_json(e.get("split")?)?)))
        .collect()
}

/// Writes one monitor's `displays.<key>` object, omitting false optional flags.
/// `flip` is only emitted for `Mode::Duplicate`. Preserves any existing `split` field.
pub fn write_display_entry(displays: &mut Value, key: &str, mode: &Mode, flip: bool, muted: bool) {
    if !displays.is_object() {
        *displays = serde_json::json!({});
    }
    let existing_split = displays.get(key).and_then(|e| e.get("split")).and_then(Split::from_json);
    let mut entry = serde_json::Map::new();
    match mode {
        Mode::Own => {
            entry.insert("mode".into(), serde_json::json!("own"));
        }
        Mode::Duplicate(of) => {
            entry.insert("mode".into(), serde_json::json!("duplicate"));
            entry.insert("of".into(), serde_json::json!(of));
            if flip {
                entry.insert("flip".into(), serde_json::json!(true));
            }
        }
        Mode::Extend(of) => {
            entry.insert("mode".into(), serde_json::json!("extend"));
            entry.insert("of".into(), serde_json::json!(of));
        }
    }
    if muted {
        entry.insert("muted".into(), serde_json::json!(true));
    }
    if let Some(split) = existing_split {
        entry.insert("split".into(), split.to_json());
    }
    displays[key] = Value::Object(entry);
}

/// Sets or clears a physical monitor's `displays.<key>.split` field while preserving other fields.
pub fn write_display_split(displays: &mut Value, key: &str, split: &Split) {
    if !displays.is_object() {
        *displays = serde_json::json!({});
    }
    let mut entry = displays.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
    if !entry.contains_key("mode") {
        entry.insert("mode".into(), serde_json::json!("own"));
    }
    if split.is_active() {
        entry.insert("split".into(), split.to_json());
    } else {
        entry.remove("split");
    }
    displays[key] = Value::Object(entry);
}

/// Expands physical outputs into logical `Region`s according to `splits`.
pub fn expand_splits(
    physical: &[ScreenInfo],
    splits: &HashMap<String, Split>,
    alloc_id: &mut impl FnMut(u32, usize) -> u32,
) -> Vec<Region> {
    let phys_keys = keys(physical);
    let mut out = Vec::with_capacity(physical.len());
    for (i, s) in physical.iter().enumerate() {
        let phys_plain = plain_key(s);
        let phys_key = phys_keys[i].clone();
        let split = lookup(splits, &phys_key, s).cloned().unwrap_or_default();
        let extent = s.size.map(|v| v.max(0) as u32);
        if !split.is_active() || !split.fits(extent) {
            out.push(Region {
                output_id: s.id,
                index: 0,
                split: Split::unsplit(),
                info: s.clone(),
                key: phys_key.clone(),
                physical_key: phys_key,
                physical_plain: phys_plain,
                physical_name: s.name.clone(),
            });
            continue;
        }
        for idx in 0..split.regions() {
            let [x, y, w, h] = split.rect(idx, extent).map(|v| v as i32);
            let info = ScreenInfo {
                id: alloc_id(s.id, idx),
                name: format!("{}#{}", s.name, idx + 1),
                make: s.make.clone(),
                model: s.model.clone(),
                pos: [s.pos[0] + x, s.pos[1] + y],
                size: [w, h],
            };
            out.push(Region {
                output_id: s.id,
                index: idx,
                split: split.clone(),
                info,
                key: format!("{phys_key}#{}", idx + 1),
                physical_key: phys_key.clone(),
                physical_plain: phys_plain.clone(),
                physical_name: s.name.clone(),
            });
        }
    }
    out
}

/// Which screen IDs in each resolved group should be flipped horizontally.
/// Only `duplicate` follower displays can be flipped; a group's anchor (source) display is never flipped.
pub fn resolve_flips_regions(
    regions: &[Region],
    displays: &HashMap<String, Mode>,
    flips: &HashMap<String, bool>,
    groups: &[Group],
) -> Vec<HashSet<u32>> {
    groups
        .iter()
        .map(|g| {
            let mut set = HashSet::new();
            for &(id, _) in g.members.iter().skip(1) {
                let Some(r) = regions.iter().find(|r| r.info.id == id) else { continue };
                let default_dup = !r.split.is_active();
                let is_dup = match r.lookup_in(displays) {
                    Some(Mode::Duplicate(_)) => true,
                    None => default_dup,
                    _ => false,
                };
                if is_dup && r.lookup_in(flips).copied().unwrap_or(false) {
                    set.insert(id);
                }
            }
            set
        })
        .collect()
}

#[cfg(test)]
pub fn resolve_flips(
    s: &[ScreenInfo],
    displays: &HashMap<String, Mode>,
    flips: &HashMap<String, bool>,
    groups: &[Group],
) -> Vec<HashSet<u32>> {
    let regions = expand_splits(s, &HashMap::new(), &mut |id, _| id);
    resolve_flips_regions(&regions, displays, flips, groups)
}

/// Validates that `name` refers to a connected `duplicate` (clone) display and not a source/anchor display.
/// Returns `(region_key, duplicate_target_key)`.
pub fn validate_flip_regions(
    regions: &[Region],
    displays: &HashMap<String, Mode>,
    groups: &[Group],
    name: &str,
) -> Result<(String, String), String> {
    let Some(r) = regions.iter().find(|r| r.info.name == name) else {
        let names: Vec<_> = regions.iter().map(|r| r.info.name.as_str()).collect();
        return Err(format!("screen {name} not connected (have {names:?})"));
    };
    let id = r.info.id;
    let Some(g) = groups.iter().find(|g| g.members.iter().any(|m| m.0 == id)) else {
        return Err("no screens connected".into());
    };
    if g.members[0].0 == id {
        return Err(FLIP_LIMITATION_MSG.into());
    }
    let infos: Vec<ScreenInfo> = regions.iter().map(|r| r.info.clone()).collect();
    let f = first(&infos).ok_or("no screens connected")?;
    match r.lookup_in(displays) {
        Some(Mode::Duplicate(of)) => Ok((r.key.clone(), of.clone())),
        None if r.split.is_active() => Err(FLIP_LIMITATION_MSG.into()),
        None => Ok((r.key.clone(), regions[f].key.clone())),
        Some(Mode::Own) => Err(FLIP_LIMITATION_MSG.into()),
        Some(Mode::Extend(_)) => Err("only a duplicate (clone) display can be flipped".into()),
    }
}

#[cfg(test)]
pub fn validate_flip(
    infos: &[ScreenInfo],
    displays: &HashMap<String, Mode>,
    groups: &[Group],
    name: &str,
) -> Result<(String, String), String> {
    let regions = expand_splits(infos, &HashMap::new(), &mut |id, _| id);
    validate_flip_regions(&regions, displays, groups, name)
}

/// Copy `src_key`'s wallpaper and playlist assignments to `dst_key`.
/// Switches `dst_key` to `Mode::Own` and clears any clone flip flag on it.
/// Returns whether `dst_key`'s display mode or flip flag changed.
pub fn copy_assignments(
    displays: &mut HashMap<String, Mode>,
    flips: &mut HashMap<String, bool>,
    saved: &mut HashMap<String, String>,
    playlists: &mut HashMap<String, String>,
    src_key: &str,
    dst_key: &str,
) -> Result<bool, String> {
    if src_key == dst_key {
        return Err("cannot copy a display to itself".into());
    }
    match saved.get(src_key).cloned() {
        Some(id) => {
            saved.insert(dst_key.to_string(), id);
        }
        None => {
            saved.remove(dst_key);
        }
    }
    match playlists.get(src_key).cloned() {
        Some(name) => {
            playlists.insert(dst_key.to_string(), name);
        }
        None => {
            playlists.remove(dst_key);
        }
    }
    let flip_changed = flips.remove(dst_key).unwrap_or(false);
    let mode_changed = displays.get(dst_key) != Some(&Mode::Own) || flip_changed;
    displays.insert(dst_key.to_string(), Mode::Own);
    Ok(mode_changed)
}

/// Atomically swap two displays' assigned wallpapers and playlists.
pub fn swap_assignments(
    saved: &mut HashMap<String, String>,
    playlists: &mut HashMap<String, String>,
    key_a: &str,
    key_b: &str,
) -> Result<(), String> {
    if key_a == key_b {
        return Err("cannot swap a display with itself".into());
    }
    let wp_a = saved.remove(key_a);
    let wp_b = saved.remove(key_b);
    if let Some(id) = wp_b {
        saved.insert(key_a.to_string(), id);
    }
    if let Some(id) = wp_a {
        saved.insert(key_b.to_string(), id);
    }
    let pl_a = playlists.remove(key_a);
    let pl_b = playlists.remove(key_b);
    if let Some(name) = pl_b {
        playlists.insert(key_a.to_string(), name);
    }
    if let Some(name) = pl_a {
        playlists.insert(key_b.to_string(), name);
    }
    Ok(())
}

pub fn plain_key(s: &ScreenInfo) -> String {
    let k = format!("{} {}", s.make, s.model).trim().to_string();
    if k.is_empty() { s.name.clone() } else { k }
}

pub fn keys(s: &[ScreenInfo]) -> Vec<String> {
    let plain: Vec<String> = s.iter().map(plain_key).collect();
    s.iter().zip(&plain).map(|(x, p)| if plain.iter().filter(|q| *q == p).count() > 1 { format!("{p} ({})", x.name) } else { p.clone() }).collect()
}

/// A saved entry for screen `s` known as `key` now: that key, else its plain key, else the plain key with its connector (saved while a twin was plugged in).
pub fn lookup<'a, T>(map: &'a HashMap<String, T>, key: &str, s: &ScreenInfo) -> Option<&'a T> {
    let plain = plain_key(s);
    map.get(key).or_else(|| map.get(&plain)).or_else(|| map.get(&format!("{plain} ({})", s.name)))
}

pub fn first(s: &[ScreenInfo]) -> Option<usize> {
    (0..s.len()).min_by_key(|&i| (s[i].pos[0], s[i].pos[1]))
}

fn fill(src: [f32; 4], dst: [i32; 2]) -> [f32; 4] {
    let da = dst[0] as f32 / dst[1].max(1) as f32;
    if src[2] / src[3] > da {
        let w = src[3] * da;
        [src[0] + (src[2] - w) / 2.0, src[1], w, src[3]]
    } else {
        let h = src[2] / da;
        [src[0], src[1] + (src[3] - h) / 2.0, src[2], h]
    }
}

pub fn resolve_regions(regions: &[Region], displays: &HashMap<String, Mode>) -> Vec<Group> {
    let infos: Vec<ScreenInfo> = regions.iter().map(|r| r.info.clone()).collect();
    let Some(f) = first(&infos) else { return Vec::new() };
    let plain: Vec<String> = regions.iter().map(Region::plain_key).collect();
    let mode: Vec<Mode> = (0..regions.len())
        .map(|i| {
            regions[i].lookup_in(displays).cloned().unwrap_or_else(|| {
                if i == f || regions[i].split.is_active() {
                    Mode::Own
                } else {
                    Mode::Duplicate(regions[f].key.clone())
                }
            })
        })
        .collect();
    let target = |of: &str| {
        (0..regions.len())
            .find(|&j| regions[j].key == of)
            .or_else(|| (0..regions.len()).find(|&j| plain[j] == of))
    };
    let link = |i: usize| match &mode[i] {
        Mode::Own => None,
        Mode::Duplicate(o) | Mode::Extend(o) => Some(target(o).unwrap_or(f)),
    };
    let anchor = |i: usize| {
        let (mut cur, mut seen) = (i, Vec::new());
        loop {
            let Some(next) = link(cur) else { return cur };
            if seen.contains(&cur) {
                return f;
            }
            seen.push(cur);
            cur = next;
        }
    };
    let anchors: Vec<usize> = (0..regions.len()).map(anchor).collect();
    let extends = |i: usize| anchors[i] != i && matches!(mode[i], Mode::Extend(_));
    let rect = |i: usize| {
        let s = &regions[i].info;
        [s.pos[0] as f32, s.pos[1] as f32, s.size[0] as f32, s.size[1] as f32]
    };
    let mut out = Vec::new();
    for a in (0..regions.len()).filter(|&i| anchors[i] == i) {
        let wide: Vec<usize> = std::iter::once(a)
            .chain((0..regions.len()).filter(|&i| anchors[i] == a && extends(i)))
            .collect();
        let x0 = wide.iter().map(|&i| regions[i].info.pos[0]).min().unwrap_or(0);
        let y0 = wide.iter().map(|&i| regions[i].info.pos[1]).min().unwrap_or(0);
        let x1 = wide.iter().map(|&i| regions[i].info.pos[0] + regions[i].info.size[0]).max().unwrap_or(0);
        let y1 = wide.iter().map(|&i| regions[i].info.pos[1] + regions[i].info.size[1]).max().unwrap_or(0);
        let slice = |i: usize| {
            let r = rect(i);
            [r[0] - x0 as f32, r[1] - y0 as f32, r[2], r[3]]
        };
        let mut members = vec![(regions[a].info.id, slice(a))];
        for i in (0..regions.len()).filter(|&i| i != a && anchors[i] == a) {
            let src = match link(i) {
                _ if extends(i) => slice(i),
                Some(j) if wide.contains(&j) => fill(slice(j), regions[i].info.size),
                _ => fill(slice(a), regions[i].info.size),
            };
            members.push((regions[i].info.id, src));
        }
        out.push(Group {
            anchor_key: regions[a].key.clone(),
            shared: members.len() > 1,
            members,
            picture: [(x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32],
            span: wide.iter().map(|&i| regions[i].info.id).collect(),
        });
    }
    out
}

/// The rectangle `[x, y, w, h]` that split regions `members` cover together, in their monitor's logical
/// pixels: where one web page spread over them goes. They have to be on one monitor and leave no gap.
pub fn web_split_rect(members: &[u32], regions: &[Region]) -> Result<[u32; 4], String> {
    if members.is_empty() {
        return Err("no screen region for the web wallpaper".into());
    }
    let mut seen = std::collections::HashSet::with_capacity(members.len());
    let mut cells = Vec::with_capacity(members.len());
    for &id in members {
        if !seen.insert(id) {
            return Err(format!("duplicate screen region {id} in web wallpaper span"));
        }
        let r = regions.iter().find(|r| r.info.id == id).ok_or_else(|| format!("missing screen region {id} for the web wallpaper"))?;
        cells.push(r);
    }
    let names = || cells.iter().map(|c| c.info.name.as_str()).collect::<Vec<_>>().join(", ");
    let a = cells[0];
    if cells.iter().any(|c| c.output_id != a.output_id) {
        return Err(format!("a web wallpaper cannot extend across split regions of more than one monitor ({})", names()));
    }
    // They fill their bounding box when they do not overlap and their areas add up to it.
    let bounds = |c: &Region| [0, 1].map(|k| [i64::from(c.info.pos[k]), i64::from(c.info.pos[k]) + i64::from(c.info.size[k])]);
    let boxes: Vec<[[i64; 2]; 2]> = cells.iter().map(|c| bounds(c)).collect();
    let apart = |a: &[[i64; 2]; 2], b: &[[i64; 2]; 2]| (0..2).any(|k| a[k][1] <= b[k][0] || b[k][1] <= a[k][0]);
    let area = |b: &[[i64; 2]; 2]| i128::from(b[0][1] - b[0][0]) * i128::from(b[1][1] - b[1][0]);
    let whole = boxes.iter().skip(1).fold(boxes[0], |w, b| [0, 1].map(|k| [w[k][0].min(b[k][0]), w[k][1].max(b[k][1])]));
    let overlap = boxes.iter().enumerate().any(|(i, a)| boxes[i + 1..].iter().any(|b| !apart(a, b)));
    if overlap || boxes.iter().map(area).sum::<i128>() != area(&whole) {
        return Err(format!("a web wallpaper can only extend across split regions that form a rectangle ({} do not)", names()));
    }
    let origin = regions
        .iter()
        .find(|r| r.output_id == a.output_id && r.index == 0)
        .map(|r| r.info.pos)
        .unwrap_or_else(|| {
            regions
                .iter()
                .filter(|r| r.output_id == a.output_id)
                .fold([i32::MAX; 2], |acc, r| [acc[0].min(r.info.pos[0]), acc[1].min(r.info.pos[1])])
        });
    let axis = |k: usize, label: &str| -> Result<[u32; 2], String> {
        let (lo, span) = (whole[k][0] - i64::from(origin[k]), whole[k][1] - whole[k][0]);
        let lo = u32::try_from(lo).map_err(|_| format!("web wallpaper region {label} offset {lo} is out of range"))?;
        let span = u32::try_from(span).map_err(|_| format!("web wallpaper region {label} size {span} is out of range"))?;
        Ok([lo, span])
    };
    let ([x, w], [y, h]) = (axis(0, "x")?, axis(1, "y")?);
    crate::web::check_rect([x, y, w, h])
}

#[cfg(test)]
pub fn resolve(s: &[ScreenInfo], displays: &HashMap<String, Mode>) -> Vec<Group> {
    let regions = expand_splits(s, &HashMap::new(), &mut |id, _| id);
    resolve_regions(&regions, displays)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scr(id: u32, name: &str, model: &str, pos: [i32; 2], size: [i32; 2]) -> ScreenInfo {
        ScreenInfo { id, name: name.into(), make: "Acme".into(), model: model.into(), pos, size }
    }

    fn modes(v: Value) -> HashMap<String, Mode> {
        parse_displays(&v)
    }

    #[test]
    fn displays_parse_and_skip_bad_entries() {
        let m = modes(json!({"A": {"mode": "own"}, "B": {"mode": "duplicate", "of": "A"}, "C": {"mode": "extend", "of": "A"}, "D": {"mode": "extend"}, "E": {"mode": "x"}, "F": 3}));
        assert_eq!(m.len(), 3);
        assert_eq!(m["A"], Mode::Own);
        assert_eq!(m["B"], Mode::Duplicate("A".into()));
        assert_eq!(m["C"], Mode::Extend("A".into()));
        assert!(parse_displays(&Value::Null).is_empty());
    }

    #[test]
    fn keys_add_the_connector_only_on_collision_and_fall_back_to_it_when_unnamed() {
        let mut s = vec![scr(1, "DP-1", "X1", [0, 0], [10, 10]), scr(2, "DP-2", "X1", [10, 0], [10, 10]), scr(3, "eDP-1", "L", [20, 0], [10, 10])];
        s.push(ScreenInfo { id: 4, name: "HDMI-A-1".into(), make: String::new(), model: String::new(), pos: [30, 0], size: [10, 10] });
        assert_eq!(keys(&s), ["Acme X1 (DP-1)", "Acme X1 (DP-2)", "Acme L", "HDMI-A-1"]);
    }

    #[test]
    fn lookup_tries_the_key_then_plain_then_plain_with_connector() {
        let m: HashMap<String, i32> = [("Acme X1".to_string(), 1), ("Acme X1 (DP-2)".to_string(), 2), ("Acme X2 (DP-3)".to_string(), 3)].into();
        let x1 = |name: &str| scr(0, name, "X1", [0, 0], [1, 1]);
        assert_eq!(lookup(&m, "Acme X1 (DP-2)", &x1("DP-2")), Some(&2));
        assert_eq!(lookup(&m, "Acme X1 (DP-1)", &x1("DP-1")), Some(&1));
        assert_eq!(lookup(&m, "Acme X2", &scr(0, "DP-3", "X2", [0, 0], [1, 1])), Some(&3));
        assert_eq!(lookup(&m, "Acme X2", &scr(0, "DP-4", "X2", [0, 0], [1, 1])), None);
    }

    #[test]
    fn first_is_leftmost_then_topmost() {
        let s = [scr(1, "a", "a", [1920, 0], [10, 10]), scr(2, "b", "b", [0, 500], [10, 10]), scr(3, "c", "c", [0, 0], [10, 10])];
        assert_eq!(first(&s), Some(2));
        assert_eq!(first(&[]), None);
    }

    #[test]
    fn one_screen_is_one_unshared_group() {
        let g = resolve(&[scr(7, "eDP-1", "L", [0, 0], [1920, 1080])], &HashMap::new());
        assert_eq!(g, vec![Group { anchor_key: "Acme L".into(), members: vec![(7, [0.0, 0.0, 1920.0, 1080.0])], picture: [1920, 1080], shared: false, span: vec![7] }]);
    }

    #[test]
    fn two_own_screens_are_two_groups() {
        let s = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080]), scr(2, "DP-1", "M", [1920, 0], [2560, 1440])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "own"}})));
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].anchor_key.as_str(), g[0].shared), ("Acme L", false));
        assert_eq!((g[1].anchor_key.as_str(), g[1].members.clone(), g[1].picture), ("Acme M", vec![(2, [0.0, 0.0, 2560.0, 1440.0])], [2560, 1440]));
    }

    #[test]
    fn mirrors_crop_the_anchor_picture_to_their_shape() {
        let s = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080]), scr(2, "a", "A", [1920, 0], [1920, 1080]), scr(3, "b", "B", [3840, 0], [2560, 1080]), scr(4, "c", "C", [6400, 0], [1024, 768])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "own"}, "Acme A": {"mode": "duplicate", "of": "Acme L"}, "Acme B": {"mode": "duplicate", "of": "Acme L"}, "Acme C": {"mode": "duplicate", "of": "Acme L"}})));
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].picture, [1920, 1080]);
        assert!(g[0].shared);
        assert_eq!(g[0].members, vec![(1, [0.0, 0.0, 1920.0, 1080.0]), (2, [0.0, 0.0, 1920.0, 1080.0]), (3, [0.0, 135.0, 1920.0, 810.0]), (4, [240.0, 0.0, 1440.0, 1080.0])]);
    }

    #[test]
    fn extend_side_by_side() {
        let s = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080]), scr(2, "DP-1", "M", [1920, 0], [1920, 1080])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "extend", "of": "Acme L"}})));
        assert_eq!(g[0].picture, [3840, 1080]);
        assert_eq!(g[0].members, vec![(1, [0.0, 0.0, 1920.0, 1080.0]), (2, [1920.0, 0.0, 1920.0, 1080.0])]);
    }

    #[test]
    fn extend_bottom_aligned_screens_of_different_heights() {
        let s = [scr(1, "eDP-1", "L", [0, 360], [1920, 1080]), scr(2, "DP-1", "M", [1920, 0], [2560, 1440])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "own"}, "Acme M": {"mode": "extend", "of": "Acme L"}})));
        assert_eq!(g[0].picture, [4480, 1440]);
        assert_eq!(g[0].members, vec![(1, [0.0, 360.0, 1920.0, 1080.0]), (2, [1920.0, 0.0, 2560.0, 1440.0])]);
    }

    #[test]
    fn extend_stacked() {
        let s = [scr(1, "top", "T", [0, 0], [1920, 1080]), scr(2, "bottom", "B", [0, 1080], [1920, 1080])];
        let g = resolve(&s, &modes(json!({"Acme T": {"mode": "own"}, "Acme B": {"mode": "extend", "of": "Acme T"}})));
        assert_eq!(g[0].picture, [1920, 2160]);
        assert_eq!(g[0].members, vec![(1, [0.0, 0.0, 1920.0, 1080.0]), (2, [0.0, 1080.0, 1920.0, 1080.0])]);
    }

    #[test]
    fn a_new_monitor_mirrors_the_first_screen() {
        let s = [scr(1, "DP-1", "M", [1920, 0], [1920, 1080]), scr(2, "eDP-1", "L", [0, 0], [1920, 1080])];
        let g = resolve(&s, &HashMap::new());
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].anchor_key, "Acme L");
        assert_eq!(g[0].members, vec![(2, [0.0, 0.0, 1920.0, 1080.0]), (1, [0.0, 0.0, 1920.0, 1080.0])]);
    }

    #[test]
    fn links_to_missing_monitors_and_loops_end_at_the_first_screen() {
        let s = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080]), scr(2, "a", "A", [1920, 0], [1920, 1080]), scr(3, "b", "B", [3840, 0], [1920, 1080])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "own"}, "Acme A": {"mode": "duplicate", "of": "Acme B"}, "Acme B": {"mode": "duplicate", "of": "Acme A"}})));
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].members.iter().map(|m| m.0).collect::<Vec<_>>(), [1, 2, 3]);
        let g = resolve(&s[..2], &modes(json!({"Acme L": {"mode": "own"}, "Acme A": {"mode": "duplicate", "of": "Gone"}})));
        assert_eq!((g.len(), g[0].anchor_key.as_str(), g[0].members.len()), (1, "Acme L", 2));
    }

    #[test]
    fn a_loop_through_the_first_screen_makes_it_the_anchor() {
        let s = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080]), scr(2, "a", "A", [1920, 0], [1920, 1080])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "duplicate", "of": "Acme A"}, "Acme A": {"mode": "duplicate", "of": "Acme L"}})));
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].anchor_key, "Acme L");
        assert_eq!(g[0].members.len(), 2);
    }

    #[test]
    fn links_to_followers_resolve_to_their_anchor() {
        let s = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080]), scr(2, "a", "A", [1920, 0], [1920, 1080]), scr(3, "b", "B", [3840, 0], [1920, 1080])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "own"}, "Acme A": {"mode": "duplicate", "of": "Acme L"}, "Acme B": {"mode": "duplicate", "of": "Acme A"}})));
        assert_eq!(g[0].members[2], (3, [0.0, 0.0, 1920.0, 1080.0]));
    }

    #[test]
    fn a_mirror_of_an_extended_screen_shows_that_screens_slice() {
        let s = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080]), scr(2, "a", "A", [1920, 0], [1920, 1080]), scr(3, "b", "B", [3840, 0], [1920, 1080])];
        let g = resolve(&s, &modes(json!({"Acme L": {"mode": "own"}, "Acme A": {"mode": "extend", "of": "Acme L"}, "Acme B": {"mode": "duplicate", "of": "Acme A"}})));
        assert_eq!(g[0].picture, [3840, 1080]);
        assert_eq!(g[0].members[2], (3, [1920.0, 0.0, 1920.0, 1080.0]));
    }

    #[test]
    fn displays_parse_flip_and_muted_with_backward_compat() {
        let raw = json!({
            "A": {"mode": "own", "muted": true, "flip": true},
            "B": {"mode": "duplicate", "of": "A", "flip": true, "muted": false},
            "C": {"mode": "duplicate", "of": "A", "flip": false},
            "D": {"mode": "extend", "of": "A", "flip": true, "muted": true},
            "E": {"mode": "own"},
            "F": {"muted": true},
            "G": {"mode": "duplicate", "of": "A", "flip": "yes", "muted": 1}
        });
        let m = parse_displays(&raw);
        assert_eq!(m.len(), 6);
        assert_eq!(m["A"], Mode::Own);
        assert_eq!(m["B"], Mode::Duplicate("A".into()));
        assert_eq!(m["D"], Mode::Extend("A".into()));

        let flips = parse_flips(&raw);
        assert_eq!(flips, HashMap::from([("B".to_string(), true)]));

        let muted = parse_muted(&raw);
        assert_eq!(muted, HashMap::from([("A".to_string(), true), ("D".to_string(), true), ("F".to_string(), true)]));
        assert!(parse_flips(&Value::Null).is_empty());
        assert!(parse_muted(&Value::Null).is_empty());
    }

    #[test]
    fn write_display_entry_omits_false_flags_and_strips_flip_from_non_duplicates() {
        let mut d = Value::Null;
        write_display_entry(&mut d, "A", &Mode::Own, true, true);
        assert_eq!(d["A"], json!({"mode": "own", "muted": true}));
        write_display_entry(&mut d, "B", &Mode::Duplicate("A".into()), true, false);
        assert_eq!(d["B"], json!({"mode": "duplicate", "of": "A", "flip": true}));
        write_display_entry(&mut d, "B", &Mode::Duplicate("A".into()), false, false);
        assert_eq!(d["B"], json!({"mode": "duplicate", "of": "A"}));
        write_display_entry(&mut d, "C", &Mode::Extend("A".into()), true, true);
        assert_eq!(d["C"], json!({"mode": "extend", "of": "A", "muted": true}));
    }

    #[test]
    fn clone_flip_validates_and_never_flips_the_source_display() {
        let one = [scr(1, "eDP-1", "L", [0, 0], [1920, 1080])];
        let g_one = resolve(&one, &HashMap::new());
        assert_eq!(validate_flip(&one, &HashMap::new(), &g_one, "eDP-1"), Err(FLIP_LIMITATION_MSG.into()));
        assert_eq!(resolve_flips(&one, &HashMap::new(), &HashMap::from([("Acme L".into(), true)]), &g_one), vec![HashSet::new()]);

        let s = [
            scr(1, "eDP-1", "L", [0, 0], [1920, 1080]),
            scr(2, "DP-1", "M", [1920, 0], [1920, 1080]),
            scr(3, "DP-2", "N", [3840, 0], [1920, 1080]),
        ];
        let displays = modes(json!({
            "Acme L": {"mode": "own"},
            "Acme M": {"mode": "duplicate", "of": "Acme L"},
            "Acme N": {"mode": "extend", "of": "Acme L"}
        }));
        let groups = resolve(&s, &displays);
        assert_eq!(validate_flip(&s, &displays, &groups, "eDP-1"), Err(FLIP_LIMITATION_MSG.into()));
        assert_eq!(validate_flip(&s, &displays, &groups, "DP-1"), Ok(("Acme M".into(), "Acme L".into())));
        assert!(validate_flip(&s, &displays, &groups, "DP-2").is_err());
        assert!(validate_flip(&s, &displays, &groups, "NOPE").is_err());

        let flips = HashMap::from([("Acme L".into(), true), ("Acme M".into(), true), ("Acme N".into(), true)]);
        assert_eq!(resolve_flips(&s, &displays, &flips, &groups), vec![HashSet::from([2])]);

        // Even a loop where both screens request flip keeps the chosen anchor unflipped.
        let loop_disp = modes(json!({
            "Acme L": {"mode": "duplicate", "of": "Acme M"},
            "Acme M": {"mode": "duplicate", "of": "Acme L"}
        }));
        let loop_groups = resolve(&s[..2], &loop_disp);
        let loop_flips = HashMap::from([("Acme L".into(), true), ("Acme M".into(), true)]);
        assert_eq!(validate_flip(&s[..2], &loop_disp, &loop_groups, "eDP-1"), Err(FLIP_LIMITATION_MSG.into()));
        assert_eq!(resolve_flips(&s[..2], &loop_disp, &loop_flips, &loop_groups), vec![HashSet::from([2])]);
    }

    #[test]
    fn copy_assignments_copies_wallpaper_and_playlist_and_sets_target_own() {
        let mut displays = modes(json!({"A": {"mode": "own"}, "B": {"mode": "duplicate", "of": "A"}}));
        let mut flips = HashMap::from([("B".to_string(), true)]);
        let mut saved = HashMap::from([("A".to_string(), "111".to_string())]);
        let mut playlists = HashMap::from([("A".to_string(), "Mix".to_string()), ("B".to_string(), "Old".to_string())]);

        assert_eq!(copy_assignments(&mut displays, &mut flips, &mut saved, &mut playlists, "A", "A"), Err("cannot copy a display to itself".into()));
        assert_eq!(copy_assignments(&mut displays, &mut flips, &mut saved, &mut playlists, "A", "B"), Ok(true));
        assert_eq!(displays["B"], Mode::Own);
        assert!(!flips.contains_key("B"));
        assert_eq!(saved.get("B").map(String::as_str), Some("111"));
        assert_eq!(playlists.get("B").map(String::as_str), Some("Mix"));

        // Copying again when target is already own reports no mode change.
        playlists.remove("A");
        assert_eq!(copy_assignments(&mut displays, &mut flips, &mut saved, &mut playlists, "A", "B"), Ok(false));
        assert!(!playlists.contains_key("B"));

        // Copying from an empty screen clears the target.
        saved.remove("A");
        assert_eq!(copy_assignments(&mut displays, &mut flips, &mut saved, &mut playlists, "A", "B"), Ok(false));
        assert!(!saved.contains_key("B"));
    }

    #[test]
    fn swap_assignments_swaps_wallpapers_and_playlists_including_missing_entries() {
        let mut saved = HashMap::from([("A".to_string(), "111".to_string()), ("B".to_string(), "222".to_string())]);
        let mut playlists = HashMap::from([("A".to_string(), "Day".to_string())]);

        assert_eq!(swap_assignments(&mut saved, &mut playlists, "A", "A"), Err("cannot swap a display with itself".into()));
        swap_assignments(&mut saved, &mut playlists, "A", "B").unwrap();
        assert_eq!(saved.get("A").map(String::as_str), Some("222"));
        assert_eq!(saved.get("B").map(String::as_str), Some("111"));
        assert!(!playlists.contains_key("A"));
        assert_eq!(playlists.get("B").map(String::as_str), Some("Day"));

        saved.remove("A");
        swap_assignments(&mut saved, &mut playlists, "A", "B").unwrap();
        assert_eq!(saved.get("A").map(String::as_str), Some("111"));
        assert!(!saved.contains_key("B"));
        assert_eq!(playlists.get("A").map(String::as_str), Some("Day"));
        assert!(!playlists.contains_key("B"));
    }

    #[test]
    fn split_parses_bounds_and_tiles_without_gaps_or_overlaps() {
        assert_eq!(Split::parse("off"), Some(Split::unsplit()));
        assert_eq!(Split::parse("NONE"), Some(Split::unsplit()));
        assert_eq!(Split::parse("1x1"), Some(Split::unsplit()));
        assert_eq!(Split::parse("2x1"), Some(Split::Grid { cols: 2, rows: 1 }));
        assert_eq!(Split::parse("3X2"), Some(Split::Grid { cols: 3, rows: 2 }));
        assert_eq!(Split::parse("2×2"), Some(Split::Grid { cols: 2, rows: 2 }));
        assert_eq!(Split::parse("4x4"), Some(Split::Grid { cols: 4, rows: 4 }));
        for bad in ["", "0x1", "1x0", "5x1", "1x5", "2", "axb", "2x-1"] {
            assert_eq!(Split::parse(bad), None, "expected None for {bad:?}");
        }
        assert!(!Split::unsplit().is_active());
        assert_eq!(Split::unsplit().format_short(), "off");
        assert!(Split::Grid { cols: 2, rows: 1 }.is_active());
        assert_eq!(Split::Grid { cols: 2, rows: 3 }.format_short(), "2x3");

        // Non-divisible extent (1920x1080 split 3x3) tiles exact edges with zero gaps/overlaps.
        let s3 = Split::Grid { cols: 3, rows: 3 };
        let mut area = 0u64;
        for row in 0..3 {
            let mut x_cursor = 0u32;
            for col in 0..3 {
                let [x, y, w, h] = s3.rect(row * 3 + col, [1920, 1080]);
                assert_eq!(x, x_cursor);
                x_cursor += w;
                assert!(y + h <= 1080);
                area += u64::from(w) * u64::from(h);
            }
            assert_eq!(x_cursor, 1920);
        }
        assert_eq!(area, 1920 * 1080);

        let s2 = Split::Grid { cols: 3, rows: 1 };
        let regions = expand_splits(&[scr(1, "DP-1", "UW", [100, 50], [1000, 600])], &HashMap::from([("Acme UW".to_string(), s2)]), &mut |_, i| i as u32);
        let [([x0, y0], [w0, h0]), ([x1, _], [w1, _]), ([x2, _], [w2, _])] = [0, 1, 2].map(|i: usize| (regions[i].info.pos, regions[i].info.size));
        assert_eq!((x0, y0, h0), (100, 50, 600));
        assert_eq!(x1, x0 + w0);
        assert_eq!(x2, x1 + w1);
        assert_eq!(x2 + w2, 1100);
    }

    #[test]
    fn parse_splits_and_write_helpers_preserve_existing_fields() {
        let raw = json!({
            "Acme W": {"mode": "own", "split": {"cols": 2, "rows": 1}, "muted": true},
            "Acme One": {"mode": "own", "split": {"cols": 1, "rows": 1}},
            "Acme Bad1": {"mode": "own", "split": {"cols": 5, "rows": 1}},
            "Acme Bad2": {"mode": "own", "split": {"cols": 0, "rows": 2}},
            "Acme Bad3": {"mode": "own", "split": "2x1"},
            "Acme Bad4": {"mode": "own", "split": {"cols": 2}}
        });
        let splits = parse_splits(&raw);
        assert_eq!(splits, HashMap::from([("Acme W".to_string(), Split::Grid { cols: 2, rows: 1 })]));

        let mut d = json!({"Acme W": {"mode": "own", "muted": true}});
        write_display_split(&mut d, "Acme W", &Split::Grid { cols: 2, rows: 1 });
        assert_eq!(d["Acme W"], json!({"mode": "own", "muted": true, "split": {"cols": 2, "rows": 1}}));

        // write_display_entry preserves split on that key.
        write_display_entry(&mut d, "Acme W", &Mode::Own, false, false);
        assert_eq!(d["Acme W"], json!({"mode": "own", "split": {"cols": 2, "rows": 1}}));

        // Clearing split removes only the split field.
        write_display_split(&mut d, "Acme W", &Split::unsplit());
        assert_eq!(d["Acme W"], json!({"mode": "own"}));

        // Setting split on a new key creates mode=own alongside split.
        write_display_split(&mut d, "Acme New", &Split::Grid { cols: 2, rows: 2 });
        assert_eq!(d["Acme New"], json!({"mode": "own", "split": {"cols": 2, "rows": 2}}));
    }

    #[test]
    fn expand_splits_and_resolve_regions_default_split_cells_to_own() {
        let physical = [scr(1, "DP-1", "UW", [0, 0], [3840, 1080])];
        let splits = HashMap::from([("Acme UW".to_string(), Split::Grid { cols: 2, rows: 1 })]);
        let mut next_id = 100u32;
        let regions = expand_splits(&physical, &splits, &mut |_, _| {
            let id = next_id;
            next_id += 1;
            id
        });
        assert_eq!(regions.len(), 2);
        assert_eq!((regions[0].info.name.as_str(), regions[0].key.as_str(), regions[0].info.pos, regions[0].info.size), ("DP-1#1", "Acme UW#1", [0, 0], [1920, 1080]));
        assert_eq!((regions[1].info.name.as_str(), regions[1].key.as_str(), regions[1].info.pos, regions[1].info.size), ("DP-1#2", "Acme UW#2", [1920, 0], [1920, 1080]));

        // Both regions default to Mode::Own (two independent groups) rather than duplicating #1.
        let groups = resolve_regions(&regions, &HashMap::new());
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].anchor_key, "Acme UW#1");
        assert_eq!(groups[1].anchor_key, "Acme UW#2");
        assert!(!groups[0].shared && !groups[1].shared);

        // Explicit duplicate on #2 shares #1's picture and allows flipping #2.
        let displays = modes(json!({"Acme UW#2": {"mode": "duplicate", "of": "Acme UW#1"}}));
        let groups_dup = resolve_regions(&regions, &displays);
        assert_eq!(groups_dup.len(), 1);
        assert!(groups_dup[0].shared);
        assert_eq!(validate_flip_regions(&regions, &displays, &groups_dup, "DP-1#2"), Ok(("Acme UW#2".into(), "Acme UW#1".into())));
        assert_eq!(validate_flip_regions(&regions, &displays, &groups_dup, "DP-1#1"), Err(FLIP_LIMITATION_MSG.into()));
        let flips = HashMap::from([("Acme UW#2".to_string(), true)]);
        assert_eq!(resolve_flips_regions(&regions, &displays, &flips, &groups_dup), vec![HashSet::from([101])]);
    }

    #[test]
    fn twin_monitor_split_region_keys_disambiguate_and_fallback_cleanly() {
        let physical = [
            scr(1, "DP-1", "UW", [0, 0], [3440, 1440]),
            scr(2, "DP-2", "UW", [3440, 0], [3440, 1440]),
        ];
        let splits = HashMap::from([("Acme UW (DP-2)".to_string(), Split::Grid { cols: 2, rows: 1 })]);
        let mut next_id = 200u32;
        let regions = expand_splits(&physical, &splits, &mut |_, _| {
            let id = next_id;
            next_id += 1;
            id
        });
        assert_eq!(regions.len(), 3);
        assert_eq!(regions[0].key, "Acme UW (DP-1)");
        assert_eq!(regions[1].key, "Acme UW (DP-2)#1");
        assert_eq!(regions[2].key, "Acme UW (DP-2)#2");
        let saved = HashMap::from([("Acme UW#2".to_string(), "777".to_string())]);
        assert_eq!(regions[2].lookup_in(&saved).map(String::as_str), Some("777"));
    }

    /// Monitors as `(size, split)`, left to right from x = 100. Cell ids are `monitor * 100 + cell`, from 0, and a
    /// monitor's own id is `monitor * 100 + 50`.
    fn split_monitors(monitors: &[([i32; 2], (u8, u8))]) -> Vec<Region> {
        let monitors: Vec<_> = monitors.iter().map(|&(size, (cols, rows))| (size, Split::Grid { cols, rows })).collect();
        monitors_with(&monitors)
    }

    fn monitors_with(monitors: &[([i32; 2], Split)]) -> Vec<Region> {
        let mut x = 100;
        let mut infos = Vec::new();
        let mut splits = HashMap::new();
        for (i, &(size, ref split)) in monitors.iter().enumerate() {
            infos.push(scr(i as u32 * 100 + 50, &format!("DP-{i}"), &format!("M{i}"), [x, -50], size));
            splits.insert(format!("Acme M{i}"), split.clone());
            x += size[0];
        }
        expand_splits(&infos, &splits, &mut |out, i| out - 50 + i as u32)
    }

    #[test]
    fn web_split_rect_joins_cells_on_exact_pixels() {
        let rect = |size, split, cells: &[u32]| web_split_rect(cells, &split_monitors(&[(size, split)]));
        let hd = [1920, 1080];
        assert_eq!(rect(hd, (2, 1), &[0]), Ok([0, 0, 960, 1080]));
        assert_eq!(rect(hd, (2, 1), &[0, 1]), Ok([0, 0, 1920, 1080]));
        assert_eq!(rect(hd, (1, 2), &[1, 0]), Ok([0, 0, 1920, 1080]));
        assert_eq!(rect(hd, (2, 2), &[0, 1, 2, 3]), Ok([0, 0, 1920, 1080]));
        assert_eq!(rect(hd, (2, 2), &[1, 3]), Ok([960, 0, 960, 1080]));
        // 2 columns by 4 rows, and 4 by 2.
        assert_eq!(rect(hd, (2, 4), &[2, 3, 4, 5]), Ok([0, 270, 1920, 540]));
        assert_eq!(rect(hd, (4, 2), &[1, 2, 5, 6]), Ok([480, 0, 960, 1080]));
        assert_eq!(rect(hd, (4, 2), &[5, 6, 7]), Ok([480, 540, 1440, 540]));
        assert_eq!(rect(hd, (3, 3), &[4, 5, 7, 8]), Ok([640, 360, 1280, 720]));
        // Columns at 0, 455, 910, 1366 and rows at 0, 256, 512, 768.
        assert_eq!(rect([1366, 768], (3, 3), &[1, 2, 4, 5]), Ok([455, 0, 911, 512]));
        assert_eq!(rect([1366, 768], (3, 3), &[0, 1]), Ok([0, 0, 910, 256]));
    }

    /// Every rectangle of cells against the cells' own rects, so a joined page meets its neighbours exactly.
    #[test]
    fn web_split_rect_matches_its_cells_for_every_rectangle() {
        for size in [[1920, 1080], [1707, 961], [1366, 768], [2561, 1439]] {
            for (cols, rows) in (1..=4).flat_map(|c| (1..=4).map(move |r| (c, r))).filter(|&s| s != (1, 1)) {
                let split = Split::Grid { cols, rows };
                let regions = split_monitors(&[([800, 600], (2, 2)), (size, (cols, rows))]);
                let cell = |c: u8, r: u8| split.rect(usize::from(r * cols + c), size.map(|v| v as u32));
                for (c0, c1) in (0..cols).flat_map(|a| (a..cols).map(move |b| (a, b))) {
                    for (r0, r1) in (0..rows).flat_map(|a| (a..rows).map(move |b| (a, b))) {
                        let ids: Vec<u32> = regions.iter().filter(|r| r.output_id == 150 && (c0..=c1).contains(&(r.index as u8 % cols)) && (r0..=r1).contains(&(r.index as u8 / cols))).map(|r| r.info.id).collect();
                        let ([x0, y0, ..], [x1, y1, w1, h1]) = (cell(c0, r0), cell(c1, r1));
                        assert_eq!(web_split_rect(&ids, &regions), Ok([x0, y0, x1 + w1 - x0, y1 + h1 - y0]), "{size:?} {split:?} {ids:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn web_split_rect_refuses_gaps_and_several_monitors() {
        let regions = split_monitors(&[([1920, 1080], (3, 3)), ([1920, 1080], (2, 1)), ([1920, 1080], (1, 1))]);
        let err = |ids: &[u32]| web_split_rect(ids, &regions).unwrap_err();
        let ring = [0, 1, 2, 3, 5, 6, 7, 8];
        for bent in [&[0, 1, 3][..], &[0, 4], &[0, 2], &[0, 8], &ring] {
            assert!(err(bent).contains("form a rectangle"), "{bent:?}");
        }
        assert!(err(&[0, 1, 3]).contains("DP-0#1, DP-0#2, DP-0#4"));
        // Neighbours on the desktop, but two monitors: split and split, split and whole.
        for wide in [&[2, 100][..], &[100, 101, 2], &[101, 250]] {
            assert!(err(wide).contains("more than one monitor"), "{wide:?}");
        }
        assert!(web_split_rect(&[], &regions).is_err());
        assert!(web_split_rect(&[999], &regions).is_err());
    }

    /// `#1` down the left, `#2` over `#3` and `#4` on the right, none of them on a grid.
    fn uneven() -> Split {
        Split::from_json(&json!({"direction": "vertical", "position": 0.3, "second": {"direction": "horizontal", "position": 0.4, "second": {"direction": "vertical", "position": 0.7}}})).unwrap()
    }

    #[test]
    fn web_split_rect_joins_uneven_regions_that_form_a_rectangle() {
        let regions = monitors_with(&[([1920, 1080], uneven()), ([1000, 1000], uneven())]);
        let rect = |ids: &[u32]| web_split_rect(ids, &regions);
        assert_eq!(rect(&[0]), Ok([0, 0, 576, 1080]));
        assert_eq!(rect(&[3]), Ok([1516, 432, 404, 648]));
        assert_eq!(rect(&[2, 3]), Ok([576, 432, 1344, 648]));
        assert_eq!(rect(&[3, 1, 2]), Ok([576, 0, 1344, 1080]));
        assert_eq!(rect(&[0, 1, 2, 3]), Ok([0, 0, 1920, 1080]));
        assert_eq!(rect(&[101, 102, 103]), Ok([300, 0, 700, 1000]));
        for bent in [&[0, 1][..], &[1, 2], &[0, 2, 3], &[0, 3], &[0, 1, 2]] {
            assert!(rect(bent).unwrap_err().contains("form a rectangle"), "{bent:?}");
        }
        assert!(rect(&[1, 2, 3, 100]).unwrap_err().contains("more than one monitor"));
        // Two that overlap are no rectangle either.
        let mut overlapping = monitors_with(&[([1000, 1000], Split::Grid { cols: 2, rows: 2 })]);
        overlapping[1].info.pos = overlapping[0].info.pos;
        assert!(web_split_rect(&[0, 1], &overlapping).unwrap_err().contains("form a rectangle"));
    }

    #[test]
    fn split_lines_make_named_regions_that_share_their_edges() {
        let d = json!({"Acme UW": {"mode": "own", "muted": true, "split": uneven().to_json()}});
        let regions = expand_splits(&[scr(1, "DP-1", "UW", [100, -50], [1920, 1080])], &parse_splits(&d), &mut |_, i| 10 + i as u32);
        let seen: Vec<_> = regions.iter().map(|r| (r.info.name.as_str(), r.key.as_str(), r.info.pos, r.info.size)).collect();
        assert_eq!(seen, [
            ("DP-1#1", "Acme UW#1", [100, -50], [576, 1080]),
            ("DP-1#2", "Acme UW#2", [676, -50], [1344, 432]),
            ("DP-1#3", "Acme UW#3", [676, 382], [940, 648]),
            ("DP-1#4", "Acme UW#4", [1616, 382], [404, 648]),
        ]);
        // A scene extended over them is one picture, and each shows its part.
        let g = resolve_regions(&regions, &modes(json!({"Acme UW#3": {"mode": "extend", "of": "Acme UW#2"}, "Acme UW#4": {"mode": "extend", "of": "Acme UW#2"}})));
        assert_eq!((g.len(), g[1].picture, &g[1].span), (2, [1344, 1080], &vec![11, 12, 13]));
        assert_eq!(g[1].members[2], (13, [940.0, 432.0, 404.0, 648.0]));

        // Changing the mode or the mute of the monitor keeps its lines.
        let mut d = d;
        write_display_entry(&mut d, "Acme UW", &Mode::Own, false, false);
        assert_eq!(d["Acme UW"], json!({"mode": "own", "split": uneven().to_json()}));
    }

    #[test]
    fn web_split_rect_stays_in_the_helpers_range() {
        let rect = |size, split, cells: &[u32]| web_split_rect(cells, &split_monitors(&[(size, split)]));
        assert_eq!(rect([16384, 16384], (4, 4), &[0, 1, 4, 5]), Ok([0, 0, 8192, 8192]));
        assert!(rect([16384, 1080], (4, 1), &[0, 1, 2]).unwrap_err().contains("invalid web region [0, 0, 12288, 1080]"));
        assert!(rect([1080, 8193], (1, 2), &[0, 1]).unwrap_err().contains("invalid web region [0, 0, 1080, 8193]"));
        // A left edge at 32768 is the last one the helper takes.
        let far = |x: i32, w: i32| {
            let mut regions = split_monitors(&[([1920, 1080], (2, 1))]);
            regions[1].info.pos[0] = 100 + x;
            regions[1].info.size[0] = w;
            web_split_rect(&[1], &regions)
        };
        assert_eq!(far(32768, 8192), Ok([32768, 0, 8192, 1080]));
        assert!(far(32769, 1).is_err());
        assert!(far(-1, 10).is_err());
        assert!(far(0, 0).is_err());
        assert!(far(i32::MAX - 100, i32::MAX).is_err());
    }

    #[test]
    fn a_group_knows_which_members_its_picture_spans() {
        let regions = split_monitors(&[([1920, 1080], (2, 2)), ([1920, 1080], (1, 1))]);
        let g = resolve_regions(&regions, &modes(json!({
            "Acme M0#2": {"mode": "extend", "of": "Acme M0#1"},
            "Acme M0#3": {"mode": "duplicate", "of": "Acme M0#1"},
            "Acme M0#4": {"mode": "own"}
        })));
        assert_eq!(g[0].span, [0, 1]);
        assert_eq!(g[0].members.len(), 4);
        assert_eq!(g[1].span, [3]);
    }

    #[test]
    fn expand_splits_never_emits_overlapping_regions_on_tiny_monitors() {
        let splits_to_test = [
            Split::Grid { cols: 2, rows: 2 },
            Split::Grid { cols: 3, rows: 1 },
            Split::Grid { cols: 1, rows: 3 },
            uneven(),
        ];
        for split in splits_to_test {
            for size in [[0, 0], [1, 1], [2, 1], [1, 2], [2, 2], [3, 2], [2, 3], [3, 3]] {
                let phys = [scr(1, "DP-1", "Tiny", [10, 20], size)];
                let map = HashMap::from([("Acme Tiny".to_string(), split.clone())]);
                let regions = expand_splits(&phys, &map, &mut |_, i| 100 + i as u32);
                if split.fits(size.map(|v| v.max(0) as u32)) {
                    assert_eq!(regions.len(), split.regions(), "{split:?} {size:?}");
                    for (i, a) in regions.iter().enumerate() {
                        assert!(a.info.size[0] >= 1 && a.info.size[1] >= 1, "{split:?} {size:?} {a:?}");
                        for b in &regions[i + 1..] {
                            let apart = a.info.pos[0] + a.info.size[0] <= b.info.pos[0]
                                || b.info.pos[0] + b.info.size[0] <= a.info.pos[0]
                                || a.info.pos[1] + a.info.size[1] <= b.info.pos[1]
                                || b.info.pos[1] + b.info.size[1] <= a.info.pos[1];
                            assert!(apart, "overlapping regions on {split:?} {size:?}: {a:?} vs {b:?}");
                        }
                    }
                    let all_ids: Vec<u32> = regions.iter().map(|r| r.info.id).collect();
                    assert_eq!(web_split_rect(&all_ids, &regions), Ok([0, 0, size[0] as u32, size[1] as u32]), "{split:?} {size:?}");
                } else {
                    assert_eq!(regions.len(), 1, "{split:?} {size:?} should fall back to unsplit");
                    assert!(!regions[0].split.is_active(), "{split:?} {size:?}");
                    assert_eq!(regions[0].info.name, "DP-1");
                }
            }
        }
    }
}

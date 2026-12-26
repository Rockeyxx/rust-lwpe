//! Which screens show which wallpaper: monitor keys, display modes, and groups of screens sharing one picture.

use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub const FLIP_LIMITATION_MSG: &str = "At least one display must be the source display and cannot be flipped.";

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

/// Writes one monitor's `displays.<key>` object, omitting false optional flags.
/// `flip` is only emitted for `Mode::Duplicate`.
pub fn write_display_entry(displays: &mut Value, key: &str, mode: &Mode, flip: bool, muted: bool) {
    if !displays.is_object() {
        *displays = serde_json::json!({});
    }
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
    displays[key] = Value::Object(entry);
}

/// Which screen IDs in each resolved group should be flipped horizontally.
/// Only `duplicate` follower displays can be flipped; a group's anchor (source) display is never flipped.
pub fn resolve_flips(
    s: &[ScreenInfo],
    displays: &HashMap<String, Mode>,
    flips: &HashMap<String, bool>,
    groups: &[Group],
) -> Vec<HashSet<u32>> {
    let ks = keys(s);
    groups
        .iter()
        .map(|g| {
            let mut set = HashSet::new();
            for &(id, _) in g.members.iter().skip(1) {
                let Some(i) = s.iter().position(|sc| sc.id == id) else { continue };
                let is_dup = matches!(lookup(displays, &ks[i], &s[i]), Some(Mode::Duplicate(_)) | None);
                if is_dup && lookup(flips, &ks[i], &s[i]).copied().unwrap_or(false) {
                    set.insert(id);
                }
            }
            set
        })
        .collect()
}

/// Validates that `name` refers to a connected `duplicate` (clone) display and not a source/anchor display.
/// Returns `(screen_key, duplicate_target_key)`.
pub fn validate_flip(
    infos: &[ScreenInfo],
    displays: &HashMap<String, Mode>,
    groups: &[Group],
    name: &str,
) -> Result<(String, String), String> {
    let Some(idx) = infos.iter().position(|s| s.name == name) else {
        let names: Vec<_> = infos.iter().map(|s| s.name.as_str()).collect();
        return Err(format!("screen {name} not connected (have {names:?})"));
    };
    let id = infos[idx].id;
    let Some(g) = groups.iter().find(|g| g.members.iter().any(|m| m.0 == id)) else {
        return Err("no screens connected".into());
    };
    if g.members[0].0 == id {
        return Err(FLIP_LIMITATION_MSG.into());
    }
    let ks = keys(infos);
    let f = first(infos).ok_or("no screens connected")?;
    match lookup(displays, &ks[idx], &infos[idx]) {
        Some(Mode::Duplicate(of)) => Ok((ks[idx].clone(), of.clone())),
        None => Ok((ks[idx].clone(), ks[f].clone())),
        Some(Mode::Own) => Err(FLIP_LIMITATION_MSG.into()),
        Some(Mode::Extend(_)) => Err("only a duplicate (clone) display can be flipped".into()),
    }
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

pub fn resolve(s: &[ScreenInfo], displays: &HashMap<String, Mode>) -> Vec<Group> {
    let Some(f) = first(s) else { return Vec::new() };
    let keys = keys(s);
    let plain: Vec<String> = s.iter().map(plain_key).collect();
    let mode: Vec<Mode> = (0..s.len())
        .map(|i| lookup(displays, &keys[i], &s[i]).cloned().unwrap_or(if i == f { Mode::Own } else { Mode::Duplicate(keys[f].clone()) }))
        .collect();
    let target = |of: &str| (0..s.len()).find(|&j| keys[j] == of).or_else(|| (0..s.len()).find(|&j| plain[j] == of));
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
    let anchors: Vec<usize> = (0..s.len()).map(anchor).collect();
    let extends = |i: usize| anchors[i] != i && matches!(mode[i], Mode::Extend(_));
    let rect = |i: usize| [s[i].pos[0] as f32, s[i].pos[1] as f32, s[i].size[0] as f32, s[i].size[1] as f32];
    let mut out = Vec::new();
    for a in (0..s.len()).filter(|&i| anchors[i] == i) {
        let wide: Vec<usize> = std::iter::once(a).chain((0..s.len()).filter(|&i| anchors[i] == a && extends(i))).collect();
        let x0 = wide.iter().map(|&i| s[i].pos[0]).min().unwrap_or(0);
        let y0 = wide.iter().map(|&i| s[i].pos[1]).min().unwrap_or(0);
        let x1 = wide.iter().map(|&i| s[i].pos[0] + s[i].size[0]).max().unwrap_or(0);
        let y1 = wide.iter().map(|&i| s[i].pos[1] + s[i].size[1]).max().unwrap_or(0);
        let slice = |i: usize| {
            let r = rect(i);
            [r[0] - x0 as f32, r[1] - y0 as f32, r[2], r[3]]
        };
        let mut members = vec![(s[a].id, slice(a))];
        for i in (0..s.len()).filter(|&i| i != a && anchors[i] == a) {
            let src = match link(i) {
                _ if extends(i) => slice(i),
                Some(j) if wide.contains(&j) => fill(slice(j), s[i].size),
                _ => fill(slice(a), s[i].size),
            };
            members.push((s[i].id, src));
        }
        out.push(Group { anchor_key: keys[a].clone(), shared: members.len() > 1, members, picture: [(x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32] });
    }
    out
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
        assert_eq!(g, vec![Group { anchor_key: "Acme L".into(), members: vec![(7, [0.0, 0.0, 1920.0, 1080.0])], picture: [1920, 1080], shared: false }]);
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
}

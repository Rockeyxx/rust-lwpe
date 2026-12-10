//! Which screens show which wallpaper: monitor keys, display modes, and groups of screens sharing one picture.

use serde_json::Value;
use std::collections::HashMap;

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
}

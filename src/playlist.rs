//! Wallpaper Engine playlists: `{name, settings, items}` files in ~/.config/rust-lwpe/playlists/<name>.json.

use crate::vk::R;
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Playlist {
    /// What `play` takes: a wallpaper folder or Workshop id.
    pub items: Vec<String>,
    /// Wallpaper Engine `daytimeend`: fraction of the day each item ends at (Time of day mode).
    pub ends: Vec<Option<f64>>,
    pub daytime: bool,
    pub delay_secs: u64,
    pub random: bool,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\']) && !name.chars().any(char::is_control)
}

pub fn path(name: &str) -> PathBuf {
    crate::ctl::config_dir().join("playlists").join(format!("{name}.json"))
}

pub fn load(name: &str) -> R<Playlist> {
    if !valid_name(name) {
        return Err(format!("{name:?}: not a playlist name").into());
    }
    let b = std::fs::read(path(name)).map_err(|e| format!("playlist {name}: {e}"))?;
    let v: Value = serde_json::from_slice(&b).map_err(|e| format!("playlist {name}: {e}"))?;
    Ok(parse(&v))
}

/// A project.json path (Wallpaper Engine's form, Windows paths too) or a folder becomes a folder if it exists, else its Workshop id.
fn item_arg(file: &str) -> String {
    let f = file.replace('\\', "/");
    let f = f.strip_suffix("/project.json").unwrap_or(&f).trim_end_matches('/');
    if Path::new(f).is_dir() {
        return f.to_string();
    }
    f.rsplit('/').next().unwrap_or(f).to_string()
}

pub fn parse(v: &Value) -> Playlist {
    let s = &v["settings"];
    let (items, ends) = v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| Some((item_arg(i.as_str().or_else(|| i["file"].as_str())?), i["daytimeend"].as_f64())))
        .unzip();
    Playlist {
        items,
        ends,
        daytime: s["mode"] == "daytime",
        delay_secs: s["delay"].as_u64().unwrap_or(60).max(1) * 60,
        random: s["order"].as_str().unwrap_or("random") == "random",
    }
}

impl Playlist {
    /// Time of day: the item whose span holds `day` (0..1).
    pub fn slot(&self, day: f64) -> usize {
        let last = self.items.len().saturating_sub(1);
        self.ends[..last].iter().position(|e| e.is_some_and(|e| day < e)).unwrap_or(last)
    }

    /// The item to show after `cur` (None: the first one). `r` is a random number.
    pub fn pick(&self, cur: Option<usize>, day: f64, r: u64) -> usize {
        let n = self.items.len().max(1);
        match (self.daytime, self.random, cur) {
            (true, ..) => self.slot(day),
            (_, true, None) => r as usize % n,
            (_, true, Some(c)) if n > 1 => (c + 1 + r as usize % (n - 1)) % n,
            (_, _, Some(c)) => (c + 1) % n,
            _ => 0,
        }
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.items.iter().position(|i| Path::new(i).file_name().is_some_and(|f| f == id))
    }

    pub fn due(&self, cur: usize, elapsed_secs: u64, day: f64) -> bool {
        if self.daytime { self.slot(day) != cur } else { elapsed_secs >= self.delay_secs }
    }
}

pub fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

pub fn today() -> f64 {
    day_fraction(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64))
}

/// Local time of day as a fraction (0..1) for a Unix time.
pub fn day_fraction(unix: i64) -> f64 {
    #[repr(C)]
    struct Tm {
        sec: i32,
        min: i32,
        hour: i32,
        _rest: [i32; 6],
        _gmtoff: i64,
        _zone: *const u8,
    }
    unsafe extern "C" {
        fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
    }
    let mut tm = Tm { sec: 0, min: 0, hour: 0, _rest: [0; 6], _gmtoff: 0, _zone: std::ptr::null() };
    // SAFETY: both pointers are valid for the call; glibc's struct tm has this layout on 64-bit Linux.
    if unsafe { localtime_r(&unix, &mut tm) }.is_null() {
        return 0.0;
    }
    (tm.hour * 3600 + tm.min * 60 + tm.sec) as f64 / 86400.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn timer(n: usize, random: bool) -> Playlist {
        Playlist { items: (0..n).map(|i| i.to_string()).collect(), ends: vec![None; n], daytime: false, delay_secs: 60, random }
    }

    #[test]
    fn parses_wallpaper_engine_playlist_with_defaults() {
        let p = parse(&json!({"name": "a", "items": [
            "C:/Program Files (x86)/Steam/steamapps/workshop/content/431960/111/project.json",
            {"file": "C:\\Steam\\workshop\\content\\431960\\222\\project.json", "daytimeend": 0.25},
            {"file": "333"}
        ]}));
        assert_eq!(p.items, ["111", "222", "333"]);
        assert_eq!(p.ends, [None, Some(0.25), None]);
        assert!(!p.daytime);
        assert!(p.random, "Wallpaper Engine's default order is random");
        assert_eq!(p.delay_secs, 3600, "default delay is 60 minutes");
    }

    #[test]
    fn parses_settings() {
        let p = parse(&json!({"settings": {"mode": "daytime", "order": "sorted", "delay": 0}, "items": []}));
        assert!(p.daytime);
        assert!(!p.random);
        assert_eq!(p.delay_secs, 60, "delay is at least one minute");
    }

    #[test]
    fn existing_folder_items_stay_folders() {
        let dir = std::env::temp_dir().join(format!("lwpe-pl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("project.json");
        let p = parse(&json!({"items": [file.to_str().unwrap(), dir.to_str().unwrap()]}));
        assert_eq!(p.items, [dir.to_str().unwrap(); 2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_are_plain_file_names() {
        assert!(valid_name("Night mix 2"));
        for bad in ["", "a/b", ".hidden", "..", "a\nb"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn load_reads_the_config_file_and_reports_missing_ones() {
        assert!(load("../x").is_err());
        let err = load("no such playlist here").unwrap_err().to_string();
        assert!(err.contains("no such playlist here"), "{err}");
    }

    #[test]
    fn time_of_day_slots_follow_daytimeend() {
        let mut p = timer(3, false);
        p.daytime = true;
        p.ends = vec![Some(0.25), Some(0.75), None];
        assert_eq!(p.slot(0.0), 0);
        assert_eq!(p.slot(0.2499), 0);
        assert_eq!(p.slot(0.25), 1);
        assert_eq!(p.slot(0.9), 2);
        assert_eq!(p.pick(Some(0), 0.5, 7), 1);
        assert!(p.due(0, 0, 0.5));
        assert!(!p.due(1, 99999, 0.5), "time of day ignores the timer");
    }

    #[test]
    fn finds_the_item_a_screen_was_showing() {
        let mut p = timer(3, false);
        p.items[1] = "/w/431960/222".into();
        assert_eq!(p.index_of("222"), Some(1));
        assert_eq!(p.index_of("2"), Some(2));
        assert_eq!(p.index_of("9"), None);
    }

    #[test]
    fn sorted_timer_walks_the_list_and_wraps() {
        let p = timer(3, false);
        assert_eq!(p.pick(None, 0.0, 5), 0);
        assert_eq!(p.pick(Some(0), 0.0, 5), 1);
        assert_eq!(p.pick(Some(2), 0.0, 5), 0);
        assert!(!p.due(0, 59, 0.0));
        assert!(p.due(0, 60, 0.0));
    }

    #[test]
    fn random_timer_never_repeats_the_current_item() {
        let p = timer(3, true);
        for r in 0..20 {
            assert!(p.pick(None, 0.0, r) < 3);
            for cur in 0..3 {
                let n = p.pick(Some(cur), 0.0, r);
                assert!(n < 3 && n != cur, "cur {cur} r {r} -> {n}");
            }
        }
        assert_eq!(timer(1, true).pick(Some(0), 0.0, 9), 0);
    }

    #[test]
    fn day_fraction_matches_date() {
        for t in [0i64, 1_765_000_000, 1_781_234_567] {
            let out = std::process::Command::new("date").args(["-d", &format!("@{t}"), "+%H %M %S"]).output().unwrap();
            let s = String::from_utf8(out.stdout).unwrap();
            let v: Vec<f64> = s.split_whitespace().map(|x| x.parse().unwrap()).collect();
            let want = (v[0] * 3600.0 + v[1] * 60.0 + v[2]) / 86400.0;
            assert!((day_fraction(t) - want).abs() < 1e-9, "{t}: {} vs {want}", day_fraction(t));
        }
    }
}

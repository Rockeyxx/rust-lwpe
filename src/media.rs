//! Now-playing info from MPRIS players (`busctl`) for scene scripts and `$mediaThumbnail` textures.

use serde_json::Value;
use std::collections::HashSet;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::RwLock;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
pub const MAX_BLOCKLIST_ENTRIES: usize = 128;
pub const MAX_BLOCKLIST_ENTRY_LEN: usize = 256;

static BLOCKLIST: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Limits on one metadata text field: how many list entries are joined, and the characters kept.
const MAX_META_ITEMS: usize = 64;
const MAX_META_CHARS: usize = 1024;

/// Normalize untrusted media blocklist entries: trim, drop empty or overlong items,
/// deduplicate case-insensitively (keeping the first spelling), and cap the list length.
pub fn normalize_blocklist<'a>(entries: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in entries {
        if out.len() >= MAX_BLOCKLIST_ENTRIES {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_BLOCKLIST_ENTRY_LEN {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn set_blocklist(entries: &[String]) {
    let norm = normalize_blocklist(entries.iter().map(String::as_str));
    if let Ok(mut guard) = BLOCKLIST.write() {
        *guard = norm;
    }
}

fn blocklist() -> Vec<String> {
    BLOCKLIST.read().map(|g| g.clone()).unwrap_or_default()
}

fn strip_instance(name: &str) -> &str {
    match name.rfind(".instance") {
        Some(i) if i > 0 => {
            let suffix = &name[i + ".instance".len()..];
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                &name[..i]
            } else {
                name
            }
        }
        _ => name,
    }
}

fn parse_root_props(json: &str) -> (String, String) {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return (String::new(), String::new());
    };
    let Some(p) = v.get("data").and_then(|d| d.get(0)) else {
        return (String::new(), String::new());
    };
    let text = |k: &str| p.get(k).and_then(|x| x.get("data")).and_then(Value::as_str).unwrap_or("").to_string();
    (text("Identity"), text("DesktopEntry"))
}

fn is_bus_name_blocked(bus_name: &str, blocklist: &[String]) -> bool {
    if blocklist.is_empty() {
        return false;
    }
    let Some(rest) = bus_name.strip_prefix(MPRIS_PREFIX) else {
        return false;
    };
    let base = strip_instance(rest);
    let bus_low = bus_name.to_lowercase();
    let rest_low = rest.to_lowercase();
    let base_low = base.to_lowercase();
    let prefix_low = MPRIS_PREFIX.to_lowercase();
    blocklist.iter().any(|entry| {
        let e = entry.trim().to_lowercase();
        if e.is_empty() {
            return false;
        }
        let e_short = e.strip_prefix(&prefix_low).unwrap_or(&e);
        e == bus_low || e_short == rest_low || e_short == base_low
    })
}

fn is_player_blocked(bus_name: &str, identity: &str, desktop_entry: &str, blocklist: &[String]) -> bool {
    if blocklist.is_empty() {
        return false;
    }
    if is_bus_name_blocked(bus_name, blocklist) {
        return true;
    }
    let id_low = identity.trim().to_lowercase();
    let de_low = desktop_entry.trim().to_lowercase();
    let de_base = de_low.strip_suffix(".desktop").unwrap_or(&de_low);
    blocklist.iter().any(|entry| {
        let e = entry.trim().to_lowercase();
        if e.is_empty() {
            return false;
        }
        let e_de = e.strip_suffix(".desktop").unwrap_or(&e);
        (!id_low.is_empty() && e == id_low)
            || (!de_low.is_empty() && (e == de_low || (!de_base.is_empty() && e_de == de_base)))
    })
}

struct PlayerCandidate {
    bus_name: String,
    identity: String,
    desktop_entry: String,
    info: MediaInfo,
}

fn select_media(candidates: impl IntoIterator<Item = PlayerCandidate>, blocklist: &[String]) -> MediaInfo {
    let infos: Vec<MediaInfo> = candidates
        .into_iter()
        .filter(|c| !is_player_blocked(&c.bus_name, &c.identity, &c.desktop_entry, blocklist))
        .map(|c| c.info)
        .collect();
    let i = infos.iter().position(|m| m.state == 1).unwrap_or(0);
    infos.into_iter().nth(i).unwrap_or_default()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    pub state: u8,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    /// Joined with a comma and no space, as WE's `MediaPropertiesEvent.genres`.
    pub genres: String,
    pub position: f64,
    pub duration: f64,
    pub art_url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MediaEvent {
    Playback(u8),
    Properties { title: String, artist: String, album: String, album_artist: String, genres: String },
    Timeline { position: f64, duration: f64 },
    Thumbnail { primary: [f32; 3], secondary: [f32; 3], tertiary: [f32; 3] },
}

pub struct Art {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
    pub primary: [f32; 3],
    pub secondary: [f32; 3],
    pub tertiary: [f32; 3],
}

pub enum Msg {
    Info(MediaInfo),
    Art(Art),
}

pub fn parse_props(json: &str) -> Option<MediaInfo> {
    let v: Value = serde_json::from_str(json).ok()?;
    let p = v.get("data")?.get(0)?;
    let get = |o: &Value, k: &str| o.get(k).and_then(|x| x.get("data")).cloned().unwrap_or(Value::Null);
    let md = get(p, "Metadata");
    // players send a list or a single string for the same key
    let joined = |k: &str, sep: &str| match get(&md, k) {
        Value::Array(a) => a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).take(MAX_META_ITEMS).collect::<Vec<_>>().join(sep),
        x => x.as_str().unwrap_or("").to_string(),
    };
    let text = |k: &str, sep: &str| joined(k, sep).chars().take(MAX_META_CHARS).collect::<String>();
    let secs = |x: Value| x.as_f64().unwrap_or(0.0) / 1e6;
    Some(MediaInfo {
        state: match get(p, "PlaybackStatus").as_str() {
            Some("Playing") => 1,
            Some("Paused") => 2,
            _ => 0,
        },
        title: text("xesam:title", ", "),
        artist: text("xesam:artist", ", "),
        album: text("xesam:album", ", "),
        album_artist: text("xesam:albumArtist", ", "),
        genres: text("xesam:genre", ","),
        position: secs(get(p, "Position")),
        duration: secs(get(&md, "mpris:length")),
        art_url: joined("mpris:artUrl", ", "),
    })
}

pub fn events(prev: &MediaInfo, cur: &MediaInfo) -> Vec<MediaEvent> {
    let mut out = vec![];
    if prev.state != cur.state {
        out.push(MediaEvent::Playback(cur.state));
    }
    if (prev.title.as_str(), prev.artist.as_str(), prev.album.as_str(), prev.album_artist.as_str(), prev.genres.as_str())
        != (cur.title.as_str(), cur.artist.as_str(), cur.album.as_str(), cur.album_artist.as_str(), cur.genres.as_str())
    {
        out.push(MediaEvent::Properties {
            title: cur.title.clone(),
            artist: cur.artist.clone(),
            album: cur.album.clone(),
            album_artist: cur.album_artist.clone(),
            genres: cur.genres.clone(),
        });
    }
    if (prev.position, prev.duration) != (cur.position, cur.duration) {
        out.push(MediaEvent::Timeline { position: cur.position, duration: cur.duration });
    }
    out
}

/// The primary, secondary and tertiary colors of RGBA art, as sRGB in `[0.0, 1.0]`: the most
/// common color, then the next most common ones that differ clearly from those before them. A
/// missing color repeats the one before it; art with no opaque pixel is all black. WE's exact
/// extraction is not yet confirmed.
pub fn accent(rgba: &[u8]) -> [[f32; 3]; 3] {
    let mut bins = vec![([0u64; 3], 0u64); 4096];
    for p in rgba.as_chunks::<4>().0.iter().filter(|p| p[3] >= 128) {
        let b = &mut bins[(p[0] as usize >> 4) << 8 | (p[1] as usize >> 4) << 4 | p[2] as usize >> 4];
        (0..3).for_each(|i| b.0[i] += p[i] as u64);
        b.1 += 1;
    }
    let mean = |b: &([u64; 3], u64)| b.0.map(|s| s as f32 / b.1.max(1) as f32 / 255.0);
    let mut by_count: Vec<_> = bins.iter().filter(|b| b.1 > 0).collect();
    by_count.sort_by_key(|b| std::cmp::Reverse(b.1));
    let primary = by_count.first().map_or([0.0; 3], |b| mean(b));
    let far = |a: [f32; 3], b: [f32; 3]| (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>() > 0.0625;
    let mut distinct = by_count.iter().map(|b| mean(b)).filter(|&c| far(c, primary));
    let secondary = distinct.next().unwrap_or(primary);
    let tertiary = distinct.find(|&c| far(c, secondary)).unwrap_or(secondary);
    [primary, secondary, tertiary]
}

/// A color for text on `primary`: the secondary color, else the tertiary, else black or white,
/// whichever first has enough contrast. WE documents this contract but not its threshold, so
/// [`MIN_TEXT_CONTRAST`] and trying the secondary first are not yet confirmed.
pub fn text_color(primary: [f32; 3], secondary: [f32; 3], tertiary: [f32; 3]) -> [f32; 3] {
    [secondary, tertiary].map(sane).into_iter().find(|&c| contrast(c, primary) >= MIN_TEXT_CONTRAST).unwrap_or_else(|| high_contrast(primary))
}

/// The lowest contrast ratio [`text_color`] accepts: WCAG 2.1 AA for body text.
const MIN_TEXT_CONTRAST: f32 = 4.5;

/// An untrusted color as finite sRGB in `[0.0, 1.0]`.
fn sane(c: [f32; 3]) -> [f32; 3] {
    c.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 })
}

/// WCAG 2.1 contrast ratio between two sRGB colors, from 1 to 21.
fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
    let lum = |c| {
        let [r, g, b] = sane(c).map(|v| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (lum(a), lum(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Black or white, whichever has the higher WCAG 2.1 contrast ratio with an sRGB color
/// (ties return white; WE's exact contrast formula is not yet confirmed).
pub fn high_contrast(c: [f32; 3]) -> [f32; 3] {
    if contrast([0.0; 3], c) > contrast([1.0; 3], c) { [0.0; 3] } else { [1.0; 3] }
}

pub fn art_path(url: &str) -> Option<PathBuf> {
    let b = url.strip_prefix("file://")?.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b.get(i + 1..i + 3).filter(|_| b[i] == b'%').and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(c) => (out.push(c), i += 3),
            None => (out.push(b[i]), i += 1),
        };
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

fn load_art(url: &str) -> Option<Art> {
    let bytes = match art_path(url) {
        Some(p) => std::fs::read(p).ok()?,
        None if url.starts_with("https://") || url.starts_with("http://") => {
            Command::new("curl").args(["-sfL", "--max-time", "5", "--max-filesize", "20000000", url]).output().ok().filter(|o| o.status.success())?.stdout
        }
        None => return None,
    };
    let img = image::load_from_memory(&bytes).ok()?;
    let img = if img.width() > 512 || img.height() > 512 { img.thumbnail(512, 512) } else { img }.into_rgba8();
    let [primary, secondary, tertiary] = accent(&img);
    Some(Art { w: img.width(), h: img.height(), rgba: img.into_raw(), primary, secondary, tertiary })
}

fn busctl(args: &[&str]) -> Option<String> {
    let o = Command::new("busctl").args(["--user", "--json=short", "--timeout=2"]).args(args).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8(o.stdout).ok())?
}

fn poll() -> MediaInfo {
    let blocklist = blocklist();
    let list: Vec<Value> = busctl(&["list", "--acquired"]).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let candidates = list
        .iter()
        .filter_map(|x| x.get("name")?.as_str().filter(|n| n.starts_with(MPRIS_PREFIX)))
        .filter(|n| !is_bus_name_blocked(n, &blocklist))
        .filter_map(|n| {
            let (identity, desktop_entry) = if blocklist.is_empty() {
                (String::new(), String::new())
            } else {
                let root = busctl(&["call", n, "/org/mpris/MediaPlayer2", "org.freedesktop.DBus.Properties", "GetAll", "s", "org.mpris.MediaPlayer2"])
                    .map(|s| parse_root_props(&s))
                    .unwrap_or_default();
                if is_player_blocked(n, &root.0, &root.1, &blocklist) {
                    return None;
                }
                root
            };
            let props = busctl(&["call", n, "/org/mpris/MediaPlayer2", "org.freedesktop.DBus.Properties", "GetAll", "s", "org.mpris.MediaPlayer2.Player"])?;
            let info = parse_props(&props)?;
            Some(PlayerCandidate { bus_name: n.to_string(), identity, desktop_entry, info })
        });
    select_media(candidates, &blocklist)
}

pub fn start() -> Receiver<Msg> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut url = String::new();
        loop {
            let m = poll();
            let new_art = (m.art_url != url).then(|| load_art(&m.art_url)).flatten();
            url.clone_from(&m.art_url);
            if tx.send(Msg::Info(m)).is_err() || new_art.is_some_and(|a| tx.send(Msg::Art(a)).is_err()) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYING: &str = r#"{"type":"a{sv}","data":[{"PlaybackStatus":{"type":"s","data":"Playing"},"Position":{"type":"x","data":61500000},"Metadata":{"type":"a{sv}","data":{"xesam:title":{"type":"s","data":"Song"},"xesam:artist":{"type":"as","data":["A","B"]},"xesam:album":{"type":"s","data":"Alb"},"xesam:albumArtist":{"type":"as","data":["C","D"]},"xesam:genre":{"type":"as","data":["Rock","Jazz"]},"mpris:length":{"type":"x","data":180000000},"mpris:artUrl":{"type":"s","data":"file:///tmp/my%20art.png"}}}}]}"#;

    #[test]
    fn parses_busctl_player_properties() {
        let m = parse_props(PLAYING).unwrap();
        assert_eq!((m.state, m.title.as_str(), m.artist.as_str(), m.album.as_str()), (1, "Song", "A, B", "Alb"));
        assert_eq!((m.position, m.duration), (61.5, 180.0));
        assert_eq!(art_path(&m.art_url).unwrap(), std::path::PathBuf::from("/tmp/my art.png"));
        let p = parse_props(r#"{"type":"a{sv}","data":[{"PlaybackStatus":{"type":"s","data":"Paused"},"Metadata":{"type":"a{sv}","data":{}}}]}"#).unwrap();
        assert_eq!((p.state, p.title.as_str(), p.duration), (2, "", 0.0));
    }

    #[test]
    fn events_report_only_what_changed() {
        let cur = parse_props(PLAYING).unwrap();
        assert_eq!(
            events(&MediaInfo::default(), &cur),
            vec![
                MediaEvent::Playback(1),
                MediaEvent::Properties { title: "Song".into(), artist: "A, B".into(), album: "Alb".into(), album_artist: "C, D".into(), genres: "Rock,Jazz".into() },
                MediaEvent::Timeline { position: 61.5, duration: 180.0 },
            ]
        );
        let later = MediaInfo { position: 62.5, ..cur.clone() };
        assert_eq!(events(&cur, &later), vec![MediaEvent::Timeline { position: 62.5, duration: 180.0 }]);
        assert_eq!(events(&cur, &cur), vec![]);
    }

    fn metadata(md: Value) -> MediaInfo {
        parse_props(&serde_json::json!({"type": "a{sv}", "data": [{"Metadata": {"type": "a{sv}", "data": md}}]}).to_string()).unwrap()
    }

    #[test]
    fn album_artist_and_genre_take_a_list_or_a_string() {
        use serde_json::json;
        let read = |v: Value| {
            let m = metadata(json!({"xesam:albumArtist": v, "xesam:genre": v}));
            (m.album_artist, m.genres)
        };
        let both = |a: &str, g: &str| (a.to_string(), g.to_string());
        assert_eq!(read(json!({"type": "as", "data": ["A", "B"]})), both("A, B", "A,B"));
        assert_eq!(read(json!({"type": "as", "data": ["A"]})), both("A", "A"));
        assert_eq!(read(json!({"type": "s", "data": "A; B"})), both("A; B", "A; B"));
        for empty in [json!({"type": "as", "data": []}), json!({"type": "as", "data": [""]}), json!({"type": "s", "data": ""})] {
            assert_eq!(read(empty), both("", ""));
        }
        let m = metadata(json!({}));
        assert_eq!((m.album_artist, m.genres), both("", ""));
        // not strings: skipped in a list, empty on their own
        assert_eq!(read(json!({"type": "av", "data": ["A", 7, null, ["x"], {"data": "y"}, "", "B"]})), both("A, B", "A,B"));
        for bad in [json!({"type": "i", "data": 7}), json!({"type": "b", "data": true}), json!({"data": null}), json!({"data": {"a": "b"}}), json!({}), json!("bare"), json!(null)] {
            assert_eq!(read(bad), both("", ""));
        }
    }

    #[test]
    fn metadata_text_is_bounded() {
        use serde_json::json;
        let long = "é".repeat(MAX_META_CHARS + 50);
        let many: Vec<String> = (0..MAX_META_ITEMS + 50).map(|i| i.to_string()).collect();
        for key in ["xesam:title", "xesam:artist", "xesam:album", "xesam:albumArtist", "xesam:genre"] {
            let read = |v: Value| {
                let m = metadata(json!({key: {"data": v}}));
                [m.title, m.artist, m.album, m.album_artist, m.genres].concat()
            };
            assert_eq!(read(json!(long)), "é".repeat(MAX_META_CHARS), "{key}");
            assert_eq!(read(json!([long, long])).chars().count(), MAX_META_CHARS, "{key}");
            let sep = if key == "xesam:genre" { "," } else { ", " };
            assert_eq!(read(json!(many)), many[..MAX_META_ITEMS].join(sep), "{key}");
        }
        // a cut URL would point somewhere else
        let url = format!("file:///{long}");
        assert_eq!(metadata(json!({"mpris:artUrl": {"data": url}})).art_url, url);
    }

    #[test]
    fn a_new_album_artist_or_genre_is_a_properties_event() {
        let cur = parse_props(PLAYING).unwrap();
        for next in [MediaInfo { album_artist: "Z".into(), ..cur.clone() }, MediaInfo { genres: "Z".into(), ..cur.clone() }] {
            let MediaInfo { title, artist, album, album_artist, genres, .. } = next.clone();
            assert_eq!(events(&cur, &next), vec![MediaEvent::Properties { title, artist, album, album_artist, genres }]);
        }
    }

    #[test]
    fn high_contrast_color_is_black_or_white() {
        let (black, white) = ([0.0; 3], [1.0; 3]);
        for (c, want) in [
            (black, white),
            (white, black),
            ([0.0, 0.0, 1.0], white),
            ([1.0, 1.0, 0.0], black),
            ([1.0, 0.0, 0.0], black),
            ([0.4; 3], white),
            ([0.5; 3], black),
            ([-1.0; 3], white),
            ([2.0; 3], black),
            ([f32::NAN; 3], white),
        ] {
            assert_eq!(high_contrast(c), want, "{c:?}");
        }
    }

    fn art(parts: &[([u8; 4], usize)]) -> Vec<u8> {
        parts.iter().flat_map(|&(c, n)| std::iter::repeat_n(c, n).flatten()).collect()
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const R: [f32; 3] = [1.0, 0.0, 0.0];
    const G: [f32; 3] = [0.0, 1.0, 0.0];
    const B: [f32; 3] = [0.0, 0.0, 1.0];

    #[test]
    fn accent_colors_are_the_most_common_distinct_ones() {
        assert_eq!(accent(&art(&[(BLUE, 10), (RED, 30), (GREEN, 20)])), [R, G, B]);
        // equal counts still give one fixed answer, whatever the pixel order
        assert_eq!(accent(&art(&[(RED, 5), (GREEN, 5), (BLUE, 5)])), accent(&art(&[(BLUE, 5), (GREEN, 5), (RED, 5)])));
        // a common near-copy of the primary or the secondary is not a third color
        let near_red = [230, 0, 0, 255];
        let near_blue = [0, 0, 220, 255];
        assert_eq!(accent(&art(&[(RED, 40), (near_red, 30), (BLUE, 20), (near_blue, 15), (GREEN, 5)])), [R, B, G]);
    }

    #[test]
    fn accent_falls_back_when_the_art_has_fewer_colors() {
        assert_eq!(accent(&art(&[(RED, 9)])), [R; 3]);
        assert_eq!(accent(&art(&[(RED, 9), (BLUE, 3)])), [R, B, B]);
        assert_eq!(accent(&art(&[(RED, 9), (BLUE, 3), ([0, 0, 220, 255], 1)])), [R, B, B]);
        // no art, a cut pixel, and fully transparent art
        for none in [vec![], vec![255, 0, 0], art(&[([255, 0, 0, 0], 4)])] {
            assert_eq!(accent(&none), [[0.0; 3]; 3]);
        }
    }

    #[test]
    fn text_color_prefers_an_art_color_that_reads_on_the_primary() {
        let (black, white) = ([0.0; 3], [1.0; 3]);
        let (navy, cream, gray) = ([0.0, 0.0, 0.3], [1.0, 0.95, 0.8], [0.3; 3]);
        for (primary, secondary, tertiary, want) in [
            (navy, cream, G, cream),
            (navy, gray, cream, cream),
            (cream, navy, gray, navy),
            (navy, gray, gray, white),
            (cream, white, G, black),
            (navy, navy, navy, white),
            (cream, cream, cream, black),
            (black, black, black, white),
        ] {
            assert_eq!(text_color(primary, secondary, tertiary), want, "{primary:?} {secondary:?} {tertiary:?}");
        }
    }

    #[test]
    fn text_color_is_always_readable_finite_and_in_range() {
        let levels = [0.0, 0.2, 0.4, 0.46, 0.5, 0.7, 1.0, -3.0, 7.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        let colors: Vec<[f32; 3]> = levels.iter().flat_map(|&a| levels.map(|b| [a, b, 0.5])).chain(levels.map(|v| [v; 3])).collect();
        for &primary in &colors {
            for &other in &colors {
                let text = text_color(primary, other, [0.5; 3]);
                assert!(text.iter().all(|v| (0.0..=1.0).contains(v)), "{primary:?} {other:?} -> {text:?}");
                assert!(contrast(text, primary) >= MIN_TEXT_CONTRAST, "{primary:?} {other:?} -> {text:?}");
            }
        }
    }

    #[test]
    fn normalize_blocklist_trims_drops_empty_overlong_dedupes_and_caps() {
        let overlong = "x".repeat(MAX_BLOCKLIST_ENTRY_LEN + 1);
        let at_limit = "y".repeat(MAX_BLOCKLIST_ENTRY_LEN);
        let mut raw = vec!["  Spotify  ", "", "   ", "spotify", "VLC", overlong.as_str(), at_limit.as_str()];
        let extras: Vec<String> = (0..MAX_BLOCKLIST_ENTRIES + 5).map(|i| format!("player{i}")).collect();
        raw.extend(extras.iter().map(String::as_str));
        let got = normalize_blocklist(raw);
        assert_eq!(got.len(), MAX_BLOCKLIST_ENTRIES);
        assert_eq!(got[0], "Spotify");
        assert_eq!(got[1], "VLC");
        assert_eq!(got[2], at_limit);
        assert_eq!(got[3], "player0");
        assert!(!got.iter().any(|s| s == &overlong));
    }

    #[test]
    fn parse_root_props_reads_identity_and_desktop_entry() {
        let json = r#"{"type":"a{sv}","data":[{"Identity":{"type":"s","data":"VLC media player"},"DesktopEntry":{"type":"s","data":"vlc"}}]}"#;
        assert_eq!(parse_root_props(json), ("VLC media player".into(), "vlc".into()));
        assert_eq!(parse_root_props(r#"{"type":"a{sv}","data":[{}]}"#), (String::new(), String::new()));
        assert_eq!(parse_root_props("not json"), (String::new(), String::new()));
    }

    #[test]
    fn blocklist_matches_bus_name_instance_identity_and_desktop_entry() {
        assert!(!is_player_blocked("org.mpris.MediaPlayer2.spotify", "Spotify", "spotify", &[]));
        assert!(is_bus_name_blocked("org.mpris.MediaPlayer2.spotify", &["Spotify".into()]));
        assert!(is_bus_name_blocked("org.mpris.MediaPlayer2.spotify", &["org.mpris.MediaPlayer2.spotify".into()]));
        assert!(is_bus_name_blocked("org.mpris.MediaPlayer2.chromium.instance1234", &["chromium".into()]));
        assert!(is_bus_name_blocked("org.mpris.MediaPlayer2.firefox.instance_1_234", &["FIREFOX".into()]));
        assert!(is_bus_name_blocked("org.mpris.MediaPlayer2.chromium.instance1234", &["chromium.instance1234".into()]));
        assert!(is_bus_name_blocked("org.mpris.MediaPlayer2.chromium.instance1234", &["org.mpris.MediaPlayer2.chromium".into()]));
        assert!(!is_bus_name_blocked("org.mpris.MediaPlayer2.chromium.instance5678", &["org.mpris.MediaPlayer2.chromium.instance1234".into()]));
        assert!(!is_bus_name_blocked("org.mpris.MediaPlayer2.chromium.instance5678", &["chromium.instance1234".into()]));
        assert!(is_bus_name_blocked("org.mpris.MediaPlayer2.instance123", &["instance123".into()]));
        assert_eq!(strip_instance("instance123"), "instance123");
        assert_eq!(strip_instance("myplayer.instance"), "myplayer.instance");
        assert_eq!(strip_instance("player.instance.extra"), "player.instance.extra");
        assert_eq!(strip_instance("org.mozilla.firefox.instance_1_2"), "org.mozilla.firefox");
        assert!(!is_bus_name_blocked("org.mpris.MediaPlayer2.mpv-backup", &["mpv".into()]));
        assert!(is_player_blocked("org.mpris.MediaPlayer2.custom", "VLC media player", "", &["vlc media player".into()]));
        assert!(is_player_blocked("org.mpris.MediaPlayer2.custom", "", "spotify", &["spotify.desktop".into()]));
        assert!(is_player_blocked("org.mpris.MediaPlayer2.custom", "", "spotify.desktop", &["Spotify".into()]));
        assert!(!is_player_blocked("org.mpris.MediaPlayer2.custom", "Other", "other", &["spotify.desktop".into()]));
        assert!(!is_player_blocked("org.mpris.MediaPlayer2.custom", "", "", &["spotify.desktop".into()]));
        assert!(!is_player_blocked("not.mpris.spotify", "", "", &["spotify".into()]));
    }

    #[test]
    fn select_media_switches_away_from_blocked_player() {
        let cand = |bus: &str, id: &str, de: &str, state: u8, title: &str| PlayerCandidate {
            bus_name: bus.into(),
            identity: id.into(),
            desktop_entry: de.into(),
            info: MediaInfo { state, title: title.into(), artist: "Art".into(), album: "Alb".into(), album_artist: String::new(), genres: String::new(), position: 10.0, duration: 100.0, art_url: String::new() },
        };
        let list = [
            cand("org.mpris.MediaPlayer2.spotify", "Spotify", "spotify", 1, "Blocked"),
            cand("org.mpris.MediaPlayer2.mpv", "mpv", "mpv", 2, "PausedOK"),
            cand("org.mpris.MediaPlayer2.chromium.instance42", "Chromium", "chromium", 1, "PlayingOK"),
        ];
        assert_eq!(select_media(list, &["spotify".into()]).title, "PlayingOK");

        let list2 = [
            cand("org.mpris.MediaPlayer2.spotify", "Spotify", "spotify", 1, "Blocked"),
            cand("org.mpris.MediaPlayer2.mpv", "mpv", "mpv", 2, "PausedOK"),
        ];
        assert_eq!(select_media(list2, &["Spotify".into()]).title, "PausedOK");
    }

    #[test]
    fn select_media_clears_state_when_all_players_are_blocked() {
        let prev = MediaInfo { state: 1, title: "Song".into(), artist: "A".into(), album: "Alb".into(), album_artist: "C".into(), genres: "Rock".into(), position: 42.0, duration: 180.0, art_url: "file:///tmp/a.png".into() };
        let cleared = select_media(
            [
                PlayerCandidate { bus_name: "org.mpris.MediaPlayer2.spotify".into(), identity: "Spotify".into(), desktop_entry: "spotify".into(), info: prev.clone() },
                PlayerCandidate { bus_name: "org.mpris.MediaPlayer2.custom".into(), identity: "VLC media player".into(), desktop_entry: "vlc".into(), info: prev.clone() },
            ],
            &["spotify".into(), "vlc media player".into()],
        );
        assert_eq!(cleared, MediaInfo::default());
        assert_eq!(
            events(&prev, &cleared),
            vec![
                MediaEvent::Playback(0),
                MediaEvent::Properties { title: String::new(), artist: String::new(), album: String::new(), album_artist: String::new(), genres: String::new() },
                MediaEvent::Timeline { position: 0.0, duration: 0.0 },
            ]
        );
    }
}

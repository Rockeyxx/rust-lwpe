//! Now-playing info from MPRIS players (`busctl`) for scene scripts and `$mediaThumbnail` textures.

use serde_json::Value;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    pub state: u8,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub position: f64,
    pub duration: f64,
    pub art_url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MediaEvent {
    Playback(u8),
    Properties { title: String, artist: String, album: String },
    Timeline { position: f64, duration: f64 },
    Thumbnail { primary: [f32; 3], secondary: [f32; 3] },
}

pub struct Art {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
    pub primary: [f32; 3],
    pub secondary: [f32; 3],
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
    let text = |k: &str| match get(&md, k) {
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        x => x.as_str().unwrap_or("").to_string(),
    };
    let secs = |x: Value| x.as_f64().unwrap_or(0.0) / 1e6;
    Some(MediaInfo {
        state: match get(p, "PlaybackStatus").as_str() {
            Some("Playing") => 1,
            Some("Paused") => 2,
            _ => 0,
        },
        title: text("xesam:title"),
        artist: text("xesam:artist"),
        album: text("xesam:album"),
        position: secs(get(p, "Position")),
        duration: secs(get(&md, "mpris:length")),
        art_url: text("mpris:artUrl"),
    })
}

pub fn events(prev: &MediaInfo, cur: &MediaInfo) -> Vec<MediaEvent> {
    let mut out = vec![];
    if prev.state != cur.state {
        out.push(MediaEvent::Playback(cur.state));
    }
    if (&prev.title, &prev.artist, &prev.album) != (&cur.title, &cur.artist, &cur.album) {
        out.push(MediaEvent::Properties { title: cur.title.clone(), artist: cur.artist.clone(), album: cur.album.clone() });
    }
    if (prev.position, prev.duration) != (cur.position, cur.duration) {
        out.push(MediaEvent::Timeline { position: cur.position, duration: cur.duration });
    }
    out
}

pub fn accent(rgba: &[u8]) -> ([f32; 3], [f32; 3]) {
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
    let far = |c: [f32; 3]| (0..3).map(|i| (c[i] - primary[i]).powi(2)).sum::<f32>() > 0.0625;
    let secondary = by_count.iter().map(|b| mean(b)).find(|&c| far(c)).unwrap_or(primary);
    (primary, secondary)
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
    let (primary, secondary) = accent(&img);
    Some(Art { w: img.width(), h: img.height(), rgba: img.into_raw(), primary, secondary })
}

fn busctl(args: &[&str]) -> Option<String> {
    let o = Command::new("busctl").args(["--user", "--json=short", "--timeout=2"]).args(args).stderr(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8(o.stdout).ok())?
}

fn poll() -> MediaInfo {
    let list: Vec<Value> = busctl(&["list", "--acquired"]).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let infos: Vec<MediaInfo> = list
        .iter()
        .filter_map(|x| x.get("name")?.as_str().filter(|n| n.starts_with("org.mpris.MediaPlayer2.")))
        .filter_map(|n| busctl(&["call", n, "/org/mpris/MediaPlayer2", "org.freedesktop.DBus.Properties", "GetAll", "s", "org.mpris.MediaPlayer2.Player"]))
        .filter_map(|s| parse_props(&s))
        .collect();
    let i = infos.iter().position(|m| m.state == 1).unwrap_or(0);
    infos.into_iter().nth(i).unwrap_or_default()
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

    const PLAYING: &str = r#"{"type":"a{sv}","data":[{"PlaybackStatus":{"type":"s","data":"Playing"},"Position":{"type":"x","data":61500000},"Metadata":{"type":"a{sv}","data":{"xesam:title":{"type":"s","data":"Song"},"xesam:artist":{"type":"as","data":["A","B"]},"xesam:album":{"type":"s","data":"Alb"},"mpris:length":{"type":"x","data":180000000},"mpris:artUrl":{"type":"s","data":"file:///tmp/my%20art.png"}}}}]}"#;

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
                MediaEvent::Properties { title: "Song".into(), artist: "A, B".into(), album: "Alb".into() },
                MediaEvent::Timeline { position: 61.5, duration: 180.0 },
            ]
        );
        let later = MediaInfo { position: 62.5, ..cur.clone() };
        assert_eq!(events(&cur, &later), vec![MediaEvent::Timeline { position: 62.5, duration: 180.0 }]);
        assert_eq!(events(&cur, &cur), vec![]);
    }

    #[test]
    fn accent_colors_are_the_two_most_common() {
        let px = |c: [u8; 3], n| std::iter::repeat_n([c[0], c[1], c[2], 255], n).flatten();
        let rgba: Vec<u8> = px([250, 10, 10], 30).chain(px([10, 10, 250], 10)).chain(px([12, 12, 248], 5)).collect();
        let (p, s) = accent(&rgba);
        assert!(p[0] > 0.9 && p[2] < 0.1 && s[2] > 0.9 && s[0] < 0.1, "{p:?} {s:?}");
        let (p, s) = accent(&px([0, 255, 0], 4).collect::<Vec<u8>>());
        assert_eq!(p, s);
    }
}

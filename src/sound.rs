use crate::ctl::{Action, AppCondition, ApplicationRule, playback_rule};
use crate::scene::{Assets, Sound};
use crate::script::SoundPatch;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub struct Player {
    master: f32,
    device: Option<String>,
    chans: HashMap<i64, Chan>,
    mute: Arc<AtomicBool>,
    pids: Arc<Mutex<Vec<i32>>>,
}

struct Chan {
    track: Track,
    /// What a script changed, which the thread takes up when the sound that plays ends.
    props: Arc<Mutex<Option<SoundPatch>>>,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    started: Instant,
    offset: f32,
}

impl Chan {
    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub type Track = (Sound, Vec<PathBuf>);

fn have_bins() -> bool {
    let ok = crate::video::find_bin("ffmpeg") && crate::video::find_bin("pacat");
    if !ok {
        eprintln!("rust-lwpe: sound needs ffmpeg and pacat on PATH");
    }
    ok
}

pub fn video_track(path: &Path) -> Vec<Track> {
    let s = Sound { id: -1, silent: false, files: vec![], volume: 1.0, mode: "loop".into(), mintime: 0.0, maxtime: 0.0 };
    if have_bins() && crate::video::has_audio(path) { vec![(s, vec![path.to_owned()])] } else { vec![] }
}

pub fn tracks(sounds: &[Sound], assets: &Assets) -> Vec<Track> {
    if sounds.is_empty() || !have_bins() {
        return Vec::new();
    }
    sounds
        .iter()
        .map(|s| (s.clone(), s.files.iter().filter_map(|f| cache_file(assets, f)).collect::<Vec<_>>()))
        .filter(|(_, files)| !files.is_empty())
        .collect()
}

pub const MAX_OUTPUT_DEVICE_LEN: usize = 256;

const PACAT_BASE_ARGS: [&str; 7] = [
    "--raw",
    "--format=s16le",
    "--rate=48000",
    "--channels=2",
    "--latency-msec=100",
    "--client-name=rust-lwpe",
    "--stream-name=wallpaper",
];

/// Normalize a configured PulseAudio/PipeWire output sink name.
/// Returns `None` for empty strings, `"default"` (case-insensitive), leading `-`,
/// whitespace/control characters, or names longer than `MAX_OUTPUT_DEVICE_LEN`.
pub fn parse_output_device(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.eq_ignore_ascii_case("default")
        || s.len() > MAX_OUTPUT_DEVICE_LEN
        || s.starts_with('-')
        || s.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(s.to_string())
}

fn pacat_args(device: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = PACAT_BASE_ARGS.into_iter().map(String::from).collect();
    if let Some(sink) = device.and_then(parse_output_device) {
        args.push(format!("--device={sink}"));
    }
    args
}

impl Player {
    pub fn start(tracks: &[Track], master: f32, on: &HashMap<i64, Option<f32>>, device: Option<&str>) -> Option<Player> {
        if tracks.is_empty() {
            return None;
        }
        let chans = tracks
            .iter()
            .map(|t| {
                let c = Chan { track: t.clone(), props: Arc::default(), stop: Arc::default(), done: Arc::default(), thread: None, started: Instant::now(), offset: 0.0 };
                (t.0.id, c)
            })
            .collect();
        let mut p = Player { master, device: device.and_then(parse_output_device), chans, mute: Arc::default(), pids: Arc::default() };
        for (s, _) in tracks {
            match on.get(&s.id) {
                Some(&v) => p.play(s.id, v),
                None if !s.silent => p.play(s.id, None),
                None => {}
            }
        }
        Some(p)
    }

    pub fn play(&mut self, id: i64, volume: Option<f32>) {
        let master = self.master;
        let device = self.device.clone();
        let Some(c) = self.chans.get_mut(&id) else { return };
        c.halt();
        (c.stop, c.done, c.started) = (Arc::default(), Arc::default(), Instant::now());
        let props = Arc::clone(&c.props);
        let (stop, done, (s, files), offset) = (Arc::clone(&c.stop), Arc::clone(&c.done), c.track.clone(), c.offset);
        let (mute, pids) = (Arc::clone(&self.mute), Arc::clone(&self.pids));
        let vol = volume.unwrap_or(s.volume) * master;
        c.thread = Some(thread::spawn(move || {
            play(s, &files, vol, device.as_deref(), &stop, &mute, offset, &pids, &props);
            done.store(true, Ordering::Relaxed);
        }));
    }

    pub fn set_props(&mut self, sp: SoundPatch) {
        if let Some(c) = self.chans.get_mut(&sp.id) {
            (c.track.0.mode, c.track.0.mintime, c.track.0.maxtime) = (sp.mode.clone(), sp.mintime, sp.maxtime);
            if let Ok(mut p) = c.props.lock() {
                *p = Some(sp);
            }
        }
    }

    pub fn pids(&self) -> Vec<i32> {
        self.pids.lock().map(|v| v.clone()).unwrap_or_default()
    }

    pub fn set_muted(&self, muted: bool) -> bool {
        self.mute.swap(muted, Ordering::Relaxed)
    }

    pub fn pause(&mut self, id: i64) {
        if let Some(c) = self.chans.get_mut(&id).filter(|c| c.thread.is_some()) {
            c.offset += c.started.elapsed().as_secs_f32();
            c.halt();
        }
    }

    pub fn stop(&mut self, id: i64) {
        if let Some(c) = self.chans.get_mut(&id) {
            c.halt();
            c.offset = 0.0;
        }
    }

    pub fn ended(&mut self) -> Vec<i64> {
        let mut out = vec![];
        for (&id, c) in &mut self.chans {
            if c.thread.is_some() && c.done.load(Ordering::Relaxed) {
                c.halt();
                c.offset = 0.0;
                out.push(id);
            }
        }
        out
    }
}

pub struct Listener {
    loud: Arc<AtomicU8>,
    apps: Arc<Mutex<Vec<String>>>,
    rules: Arc<Mutex<Vec<ApplicationRule>>>,
    sample_loudness: Arc<AtomicBool>,
    sample_gen: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// No poll thread: `loud()` is `None`, no app is playing and loudness sampling follows `sample_loudness`.
    fn idle() -> Listener {
        Listener {
            loud: Arc::default(),
            apps: Arc::default(),
            rules: Arc::default(),
            sample_loudness: Arc::new(AtomicBool::new(true)),
            sample_gen: Arc::default(),
            stop: Arc::default(),
            thread: None,
        }
    }

    pub fn start_with(sample_loudness: bool, rules: &[ApplicationRule]) -> Listener {
        let mut listener = Listener::idle();
        listener.set_rules(rules);
        listener.sample_loudness.store(sample_loudness, Ordering::Relaxed);
        let (l, st, ap) = (Arc::clone(&listener.loud), Arc::clone(&listener.stop), Arc::clone(&listener.apps));
        let (sample, sgen, rules) = (Arc::clone(&listener.sample_loudness), Arc::clone(&listener.sample_gen), Arc::clone(&listener.rules));
        listener.thread = Some(thread::spawn(move || {
            let mut last_loud: Option<Instant> = None;
            let mut seen_apps = HashMap::new();
            while !st.load(Ordering::Relaxed) {
                let json = sink_inputs_json().unwrap_or_default();
                let apps = hold_playing_apps(&mut seen_apps, parse_playing_audio_apps(&json), Instant::now(), APP_AUDIO_HOLD);
                if let Ok(mut a) = ap.lock() {
                    *a = apps;
                }
                let epoch = sgen.load(Ordering::Acquire);
                let on = sample.load(Ordering::Relaxed);
                let rules = rules.lock().map(|r| r.clone()).unwrap_or_default();
                let code = poll_loud(on, &mut last_loud, || others_loud(&json, &rules, || sample.load(Ordering::Relaxed) && sgen.load(Ordering::Acquire) == epoch));
                if sgen.load(Ordering::Acquire) == epoch {
                    if sample.load(Ordering::Relaxed) {
                        l.store(code, Ordering::Relaxed);
                    } else {
                        last_loud = None;
                        l.store(1, Ordering::Relaxed);
                    }
                } else if !sample.load(Ordering::Relaxed) {
                    last_loud = None;
                }
                sleep_unless(&st, Duration::from_secs(2));
            }
        }));
        listener
    }

    /// The application rules whose `"audio"` `"play"` apps [`Listener::loud`] does not listen to.
    pub fn set_rules(&self, rules: &[ApplicationRule]) {
        if let Ok(mut r) = self.rules.lock()
            && *r != rules
        {
            *r = rules.to_vec();
        }
    }

    /// Loudness sampling, on by default, records every other stream for 300 ms per poll. Turn it
    /// off when nothing reads [`Listener::loud`]; `playing_apps()` is unaffected.
    /// Turning sampling back on resets `loud()` to `None` until the next poll finishes so callers
    /// that mute on unknown loudness stay muted instead of trusting an old `Some(false)`.
    pub fn set_sample_loudness(&self, on: bool) {
        let prev = self.sample_loudness.swap(on, Ordering::AcqRel);
        if prev != on {
            self.sample_gen.fetch_add(1, Ordering::AcqRel);
            if on {
                self.loud.store(0, Ordering::Relaxed);
            } else {
                self.loud.store(1, Ordering::Relaxed);
            }
        }
    }

    /// `None` before the first poll. `Some(true)` when another app was heard in the last 5 seconds,
    /// apart from the apps an `"audio"` rule lets `"play"`.
    /// A poll with sampling off gives `Some(false)`.
    pub fn loud(&self) -> Option<bool> {
        match self.loud.load(Ordering::Relaxed) {
            0 => None,
            v => Some(v == 2),
        }
    }

    /// The [`parse_playing_audio_apps`] names of the last 2-second poll and of earlier polls less
    /// than 3 seconds old, sorted, without blocking on `pactl`. Empty before the first poll.
    pub fn playing_apps(&self) -> Vec<String> {
        self.apps.lock().map(|a| a.clone()).unwrap_or_default()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

const MAX_SINK_INPUTS_BYTES: usize = 2 * 1024 * 1024;
const MAX_AUDIO_APP_LEN: usize = 256;
const MAX_AUDIO_APPS: usize = 256;
/// Wallpaper Engine keeps a `playingaudio` rule on for 3 s (2.9.23 `0x1401501ab`).
const APP_AUDIO_HOLD: Duration = Duration::from_secs(3);
const AUDIO_APP_KEYS: [&str; 3] = ["application.name", "application.process.binary", "application.id"];

fn read_capped(r: impl Read, cap: usize) -> Option<String> {
    let mut buf = Vec::new();
    r.take(cap as u64 + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= cap).then(|| String::from_utf8_lossy(&buf).into_owned())
}

fn sink_inputs_json() -> Option<String> {
    let mut pactl = Command::new("pactl")
        .args(["-f", "json", "list", "sink-inputs"])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let json = pactl.stdout.take().and_then(|out| read_capped(out, MAX_SINK_INPUTS_BYTES));
    if json.is_none() {
        let _ = pactl.kill();
    }
    let _ = pactl.wait();
    json
}

/// Names of the other apps with an uncorked, unmuted PulseAudio / `pipewire-pulse` sink input,
/// from `pactl -f json list sink-inputs`. Each stream contributes its application name, process
/// binary and application id, without case-insensitive duplicates.
///
/// Stream levels are not sampled, so an open but silent stream counts.
pub fn parse_playing_audio_apps(json: &str) -> Vec<String> {
    let Ok(serde_json::Value::Array(streams)) = serde_json::from_str(json) else { return Vec::new() };
    let mut seen = HashSet::new();
    streams
        .iter()
        .filter(|s| s["corked"] == false && s["mute"] != true && s["properties"]["application.name"] != "rust-lwpe")
        .flat_map(|s| AUDIO_APP_KEYS.iter().filter_map(move |k| s["properties"][*k].as_str()))
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.len() <= MAX_AUDIO_APP_LEN && seen.insert(n.to_lowercase()))
        .take(MAX_AUDIO_APPS)
        .map(str::to_string)
        .collect()
}

/// Adds `current` to `seen` (lowercase name to display name and time last seen) and returns the
/// display names seen less than `hold` ago, so a gap between two tracks does not drop an app.
/// Past [`MAX_AUDIO_APPS`] the longest unseen are forgotten.
fn hold_playing_apps(seen: &mut HashMap<String, (String, Instant)>, current: Vec<String>, now: Instant, hold: Duration) -> Vec<String> {
    for name in current {
        seen.insert(name.to_lowercase(), (name, now));
    }
    seen.retain(|_, (_, last)| now.saturating_duration_since(*last) < hold);
    if seen.len() > MAX_AUDIO_APPS {
        let mut oldest: Vec<(Instant, String)> = seen.iter().map(|(key, (_, last))| (*last, key.clone())).collect();
        oldest.sort_unstable();
        for (_, key) in oldest.into_iter().take(seen.len() - MAX_AUDIO_APPS) {
            seen.remove(&key);
        }
    }
    let mut names: Vec<String> = seen.values().map(|(name, _)| name.clone()).collect();
    names.sort_unstable();
    names
}

/// The `Listener::loud` code of one poll: 2 while another app was heard in the last 5 seconds,
/// else 1. With `sample` off, `hear` never runs and the 5-second memory is cleared.
fn poll_loud(sample: bool, last_loud: &mut Option<Instant>, hear: impl FnOnce() -> bool) -> u8 {
    if !sample {
        *last_loud = None;
    } else if hear() {
        *last_loud = Some(Instant::now());
    }
    1 + last_loud.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) as u8
}

fn others_loud(json: &str, rules: &[ApplicationRule], still_on: impl Fn() -> bool) -> bool {
    other_streams(json, rules).into_iter().take_while(|_| still_on()).any(|i| is_loud(&sample(i)))
}

/// The streams the global `audio` rule listens to: every other app's, without those an `"audio"` rule lets
/// `"play"` (Wallpaper Engine 2.9.23 `0x140150040`).
fn other_streams(json: &str, rules: &[ApplicationRule]) -> Vec<u64> {
    let Ok(serde_json::Value::Array(v)) = serde_json::from_str(json) else { return Vec::new() };
    v.iter()
        .filter(|s| s["corked"] == false && s["properties"]["application.name"] != "rust-lwpe")
        .filter(|s| !AUDIO_APP_KEYS.iter().filter_map(|k| s["properties"][*k].as_str()).any(|app| playback_rule(rules, AppCondition::Audio, app.trim()) == Some(Action::Run)))
        .filter_map(|s| s["index"].as_u64())
        .collect()
}

fn sample(index: u64) -> Vec<u8> {
    let Ok(mut p) = die_with_parent(
        Command::new("parec")
            .args([format!("--monitor-stream={index}"), "--raw".into(), "--format=s16le".into(), "--channels=1".into(), "--rate=8000".into(), "--latency-msec=20".into()])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0),
    )
    .spawn() else { return Vec::new() };
    thread::sleep(Duration::from_millis(300));
    let _ = p.kill();
    p.wait_with_output().map(|o| o.stdout).unwrap_or_default()
}

fn is_loud(pcm: &[u8]) -> bool {
    pcm.as_chunks::<2>().0.iter().any(|b| i16::from_le_bytes(*b).unsigned_abs() > 256)
}

fn sleep_unless(stop: &AtomicBool, d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end && !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.chans.values().for_each(|c| c.stop.store(true, Ordering::Relaxed));
        self.chans.values_mut().for_each(Chan::halt);
    }
}

fn cache_file(assets: &Assets, name: &str) -> Option<PathBuf> {
    let bytes = assets.read(name)?;
    let ext = Path::new(name).extension()?.to_str()?;
    let path = crate::shader::cache_dir("sounds")?.join(format!("{}.{ext}", crate::shader::fnv128(&[name.as_bytes(), &bytes])));
    if !path.is_file() {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(&path, &bytes).ok()?;
    }
    Some(path)
}

fn ffmpeg_args(file: &Path, volume: f32, looped: bool, offset: f32) -> Vec<String> {
    let mut a: Vec<String> = ["-nostdin", "-loglevel", "error"].map(String::from).to_vec();
    if looped {
        a.extend(["-stream_loop", "-1"].map(String::from));
    }
    if offset > 0.0 {
        a.extend(["-ss".into(), offset.to_string()]);
    }
    a.extend(["-i".into(), file.display().to_string(), "-vn".into(), "-af".into(), format!("volume={volume}")]);
    a.extend(["-f", "s16le", "-ac", "2", "-ar", "48000", "-"].map(String::from));
    a
}

#[allow(clippy::too_many_arguments)]
fn play(mut s: Sound, files: &[PathBuf], volume: f32, device: Option<&str>, stop: &AtomicBool, mute: &AtomicBool, mut offset: f32, pids: &Mutex<Vec<i32>>, props: &Mutex<Option<SoundPatch>>) {
    let mut seed = Instant::now().elapsed().subsec_nanos() as u64 ^ std::process::id() as u64;
    let mut rand = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as f32 / (1u64 << 31) as f32
    };
    let mut i = 0;
    let mut active_device = device;
    let mut retried_default = false;
    while !stop.load(Ordering::Relaxed) {
        let looped = s.mode == "loop" && files.len() == 1;
        let file = if s.mode == "random" { &files[(rand() * files.len() as f32) as usize % files.len()] } else { &files[i % files.len()] };
        if !run_once(file, volume, looped, std::mem::take(&mut offset), active_device, stop, mute, pids, props) {
            if !stop.load(Ordering::Relaxed) && active_device.is_some() && !retried_default {
                eprintln!("rust-lwpe: audio output device {} failed; falling back to default sink", active_device.unwrap_or_default());
                active_device = None;
                retried_default = true;
                continue;
            }
            return;
        }
        if let Some(p) = props.lock().ok().and_then(|mut p| p.take()) {
            (s.mode, s.mintime, s.maxtime) = (p.mode, p.mintime, p.maxtime);
        }
        if s.mode == "single" {
            return;
        }
        i += 1;
        if s.mode == "random" {
            sleep_unless(stop, Duration::from_secs_f32(s.mintime + rand() * (s.maxtime - s.mintime).max(0.0)));
        }
    }
}

unsafe extern "C" {
    fn prctl(option: i32, ...) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

const FADE_IN_FRAMES: f32 = 24000.0;
const FADE_OUT_FRAMES: f32 = 480.0;

fn ramp(pcm: &mut [u8], gain: &mut f32, target: f32) {
    for frame in pcm.as_chunks_mut::<4>().0 {
        if *gain != target {
            let (frames, step) = if target > *gain { (FADE_IN_FRAMES, 1.0) } else { (FADE_OUT_FRAMES, -1.0) };
            *gain = (((*gain * frames).round() + step) / frames).clamp(target.min(*gain), target.max(*gain));
        }
        if *gain < 1.0 {
            for c in frame.as_chunks_mut::<2>().0 {
                *c = ((i16::from_le_bytes(*c) as f32 * *gain) as i16).to_le_bytes();
            }
        }
    }
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    n
}

pub(crate) fn die_with_parent(cmd: &mut Command) -> &mut Command {
    unsafe { cmd.pre_exec(|| if prctl(1, 9u64) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }) }
}

struct Pids<'a>(&'a Mutex<Vec<i32>>, Vec<i32>);

impl Pids<'_> {
    fn add(&mut self, c: &Child) {
        self.1.push(c.id() as i32);
        if let Ok(mut v) = self.0.lock() {
            v.push(c.id() as i32);
        }
    }
}

impl Drop for Pids<'_> {
    fn drop(&mut self) {
        if let Ok(mut v) = self.0.lock() {
            v.retain(|p| !self.1.contains(p));
        }
    }
}

/// Bytes of PCM in one pass of `file`, 0 when it does not decode.
fn decoded_len(file: &Path) -> u64 {
    let mut cmd = Command::new("ffmpeg");
    let Ok(mut dec) = die_with_parent(cmd.args(ffmpeg_args(file, 1.0, false, 0.0)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())).spawn() else { return 0 };
    let n = dec.stdout.take().and_then(|mut pcm| std::io::copy(&mut pcm, &mut std::io::sink()).ok()).unwrap_or(0);
    let _ = dec.wait();
    n
}

/// How many of the next `n` bytes belong to the pass that plays, when it ends within them.
fn left_of_pass(played: u64, n: usize, pass: u64) -> Option<usize> {
    let left = pass - played.checked_rem(pass)?;
    (left <= n as u64).then_some(left as usize)
}

/// Plays `file`, `looped` without an end until a pending `props` turns the loop off: then the pass that plays is the last.
#[allow(clippy::too_many_arguments)]
fn run_once(file: &Path, volume: f32, looped: bool, offset: f32, device: Option<&str>, stop: &AtomicBool, mute: &AtomicBool, pids: &Mutex<Vec<i32>>, props: &Mutex<Option<SoundPatch>>) -> bool {
    let spawn = |cmd: &mut Command| die_with_parent(cmd.stderr(Stdio::null())).spawn().ok();
    let mut mine = Pids(pids, Vec::new());
    let Some(mut dec) = spawn(Command::new("ffmpeg").args(ffmpeg_args(file, volume, looped, offset)).stdin(Stdio::null()).stdout(Stdio::piped())) else { return false };
    mine.add(&dec);
    let Some(mut pcm) = dec.stdout.take() else { return end(&mut [dec]) };
    let Some(mut sink) = spawn(
        Command::new("pacat")
            .args(pacat_args(device))
            .stdin(Stdio::piped())
            .stdout(Stdio::null()),
    ) else { return end(&mut [dec]) };
    mine.add(&sink);
    let Some(mut out) = sink.stdin.take() else { return end(&mut [dec, sink]) };
    unsafe { fcntl(out.as_raw_fd(), 1031, 4096) };
    let (mut buf, mut gain, mut eof) = ([0u8; 1920], 0.0f32, false);
    let mut played = (offset * 48000.0) as u64 * 4;
    let mut pass: Option<Arc<AtomicU64>> = None;
    loop {
        let stopping = stop.load(Ordering::Relaxed);
        if stopping && gain == 0.0 {
            break;
        }
        let mut n = read_full(&mut pcm, &mut buf);
        if n == 0 {
            eof = true;
            break;
        }
        let mut last = false;
        if looped && props.lock().is_ok_and(|p| p.as_ref().is_some_and(|p| p.mode != "loop")) {
            // measured on its own thread, as it can take longer than the sink's buffer lasts
            let pass = pass.get_or_insert_with(|| {
                let (len, file) = (Arc::new(AtomicU64::new(0)), file.to_owned());
                let measured = Arc::clone(&len);
                thread::spawn(move || measured.store(decoded_len(&file), Ordering::Relaxed));
                len
            });
            if let Some(left) = left_of_pass(played, n, pass.load(Ordering::Relaxed)) {
                (n, last) = (left, true);
            }
        }
        played += n as u64;
        ramp(&mut buf[..n], &mut gain, if stopping || mute.load(Ordering::Relaxed) { 0.0 } else { 1.0 });
        if out.write_all(&buf[..n]).is_err() {
            break;
        }
        if last {
            drop(out);
            let _ = dec.kill();
            let _ = dec.wait();
            return sink.wait().is_ok_and(|s| s.success());
        }
    }
    drop(out);
    if eof {
        return dec.wait().is_ok_and(|d| d.success()) & sink.wait().is_ok_and(|s| s.success());
    }
    let _ = dec.kill();
    let _ = dec.wait();
    let _ = sink.wait();
    false
}

fn end(procs: &mut [Child]) -> bool {
    for p in procs.iter_mut() {
        let _ = p.kill();
        let _ = p.wait();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawned_processes_are_listed_until_their_run_ends() {
        let all = Mutex::new(Vec::new());
        let mut child = Command::new("sleep").arg("5").spawn().unwrap();
        {
            let mut mine = Pids(&all, Vec::new());
            mine.add(&child);
            assert_eq!(*all.lock().unwrap(), [child.id() as i32]);
        }
        assert!(all.lock().unwrap().is_empty());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn fades_in_slowly_enough_to_hide_a_click_and_out_in_ten_milliseconds() {
        let mut pcm: Vec<u8> = std::iter::repeat_n(10000i16.to_le_bytes(), 30000 * 2).flatten().collect();
        let mut gain = 0.0;
        ramp(&mut pcm, &mut gain, 1.0);
        let l = |b: &[u8], i: usize| i16::from_le_bytes([b[i * 4], b[i * 4 + 1]]);
        assert!(l(&pcm, 0).abs() < 50 && l(&pcm, 2064) < 1000 && l(&pcm, 12000) > 4000 && l(&pcm, 12000) < 6000 && l(&pcm, 24000) == 10000 && l(&pcm, 29999) == 10000);
        assert_eq!(gain, 1.0);
        let mut pcm: Vec<u8> = std::iter::repeat_n(10000i16.to_le_bytes(), 1200 * 2).flatten().collect();
        ramp(&mut pcm, &mut gain, 0.0);
        assert!(l(&pcm, 0) > 9900 && l(&pcm, 480) == 0 && l(&pcm, 1199) == 0);
        assert_eq!(gain, 0.0);
    }

    #[test]
    fn a_loop_that_is_turned_off_stops_where_the_file_ends() {
        assert_eq!(left_of_pass(0, 1920, 0), None, "not measured yet");
        assert_eq!(left_of_pass(0, 1920, 10_000), None);
        assert_eq!(left_of_pass(9_600, 1920, 10_000), Some(400));
        assert_eq!(left_of_pass(29_600, 1920, 10_000), Some(400), "in a later pass");
        assert_eq!(left_of_pass(8_080, 1920, 10_000), Some(1920));
        assert_eq!(left_of_pass(10_000, 1920, 10_000), None, "the next pass has begun");
    }

    #[test]
    fn decode_command_loops_and_scales_volume() {
        let looped = ffmpeg_args(Path::new("/c/a.mp3"), 0.25, true, 0.0);
        assert!(looped.windows(2).any(|w| w == ["-stream_loop", "-1"]));
        assert!(looped.iter().any(|a| a == "volume=0.25"));
        assert!(!ffmpeg_args(Path::new("/c/a.mp3"), 1.0, false, 0.0).iter().any(|a| a == "-stream_loop" || a == "-ss"));
        let resumed = ffmpeg_args(Path::new("/c/a.mp3"), 1.0, false, 12.5);
        assert!(resumed.windows(3).any(|w| w == ["-ss", "12.5", "-i"]), "{resumed:?}");
    }

    #[test]
    fn other_apps_streams_exclude_ours_and_corked_ones() {
        let j = r#"[{"index":473,"corked":false,"properties":{"application.name":"WEBRTC VoiceEngine"}},
            {"index":618,"corked":false,"properties":{"application.name":"rust-lwpe"}},
            {"index":700,"corked":true,"properties":{"application.name":"Firefox"}}]"#;
        assert_eq!(other_streams(j, &[]), vec![473]);
        assert!(other_streams("not json", &[]).is_empty());
    }

    #[test]
    fn playing_apps_are_the_names_of_other_uncorked_unmuted_streams() {
        let j = r#"[
            {"corked":false,"mute":false,"properties":{"application.name":" Firefox ","application.process.binary":"firefox-bin","application.id":"org.mozilla.firefox"}},
            {"corked":true,"mute":false,"properties":{"application.name":"Paused"}},
            {"corked":false,"mute":true,"properties":{"application.name":"Muted"}},
            {"corked":false,"mute":false,"properties":{"application.name":"rust-lwpe","application.process.binary":"pacat"}},
            {"corked":false,"mute":false,"properties":{"application.name":"mpv","application.process.binary":"MPV","application.id":"  "}},
            {"corked":false,"mute":false,"properties":{"application.name":"FIREFOX","application.process.binary":42}},
            {"corked":false,"mute":false},
            "not a stream"
        ]"#;
        assert_eq!(parse_playing_audio_apps(j), ["Firefox", "firefox-bin", "org.mozilla.firefox", "mpv"]);
        for bad in ["", "not json", "{}", "null", r#"[{"corked":false"#] {
            assert!(parse_playing_audio_apps(bad).is_empty(), "{bad}");
        }
    }

    #[test]
    fn an_audio_play_rule_keeps_that_app_out_of_the_global_audio_rule() {
        let j = r#"[
            {"index":1,"corked":false,"properties":{"application.name":"Spotify","application.process.binary":"spotify-bin"}},
            {"index":2,"corked":false,"properties":{"application.name":"Chromium","application.process.binary":"discord"}},
            {"index":3,"corked":false,"properties":{"application.name":"mpv"}}
        ]"#;
        let rule = |app: &str, condition, action| ApplicationRule { app: app.into(), condition, action: crate::ctl::RuleAction::Playback(action) };
        let (audio, play) = (AppCondition::Audio, Action::Run);
        assert_eq!(other_streams(j, &[rule("spotify", audio, play)]), [2, 3]);
        assert_eq!(other_streams(j, &[rule("discord", audio, play)]), [1, 3], "matched by its binary");
        assert_eq!(other_streams(j, &[rule("spotify", audio, Action::Mute), rule("spotify", audio, play)]), [1, 2, 3], "the first rule wins");
        assert_eq!(other_streams(j, &[rule("spotify", AppCondition::Running, play)]), [1, 2, 3], "only audio rules count");
    }

    #[test]
    fn playing_apps_bound_name_length_and_count() {
        let stream = |name: String| serde_json::json!({"corked": false, "mute": false, "properties": {"application.name": name}});
        let longest = "a".repeat(MAX_AUDIO_APP_LEN);
        let mut streams = vec![stream("b".repeat(MAX_AUDIO_APP_LEN + 1)), stream(longest.clone())];
        streams.extend((0..MAX_AUDIO_APPS + 10).map(|i| stream(format!("app{i}"))));
        let apps = parse_playing_audio_apps(&serde_json::Value::Array(streams).to_string());
        assert_eq!(apps.len(), MAX_AUDIO_APPS);
        assert_eq!(apps[0], longest);
    }

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_gone_app_is_held_until_the_hold_elapses_and_reappearing_restarts_it() {
        let (mut seen, t0, hold) = (HashMap::new(), Instant::now(), Duration::from_secs(5));
        let mut at = |ms: u64, current: &[&str]| hold_playing_apps(&mut seen, names(current), t0 + Duration::from_millis(ms), hold);
        assert_eq!(at(0, &["mpv", "Spotify"]), ["Spotify", "mpv"]);
        assert_eq!(at(4999, &[]), ["Spotify", "mpv"]);
        assert_eq!(at(4999, &["mpv"]), ["Spotify", "mpv"]);
        assert_eq!(at(5000, &[]), ["mpv"]);
        assert_eq!(at(9998, &[]), ["mpv"]);
        assert!(at(9999, &[]).is_empty());
    }

    #[test]
    fn held_apps_are_deduplicated_ignoring_case_and_show_the_latest_casing() {
        let (mut seen, t0) = (HashMap::new(), Instant::now());
        hold_playing_apps(&mut seen, names(&["Firefox"]), t0, APP_AUDIO_HOLD);
        let held = hold_playing_apps(&mut seen, names(&["FIREFOX", "firefox"]), t0 + Duration::from_secs(1), APP_AUDIO_HOLD);
        assert_eq!(held, ["firefox"]);
    }

    #[test]
    fn held_apps_are_capped_by_evicting_the_oldest() {
        let (mut seen, t0) = (HashMap::new(), Instant::now());
        let batch = |prefix: &str, n: usize| (0..n).map(|i| format!("{prefix}{i:03}")).collect::<Vec<_>>();
        hold_playing_apps(&mut seen, batch("old", MAX_AUDIO_APPS), t0, APP_AUDIO_HOLD);
        let held = hold_playing_apps(&mut seen, batch("new", 10), t0 + Duration::from_secs(1), APP_AUDIO_HOLD);
        assert_eq!((held.len(), seen.len()), (MAX_AUDIO_APPS, MAX_AUDIO_APPS));
        assert_eq!(held.iter().filter(|n| n.starts_with("new")).count(), 10);
        assert_eq!(held.iter().filter(|n| n.starts_with("old")).count(), MAX_AUDIO_APPS - 10);
        let held = hold_playing_apps(&mut seen, batch("flood", MAX_AUDIO_APPS * 2), t0 + Duration::from_secs(2), APP_AUDIO_HOLD);
        assert_eq!((held.len(), seen.len()), (MAX_AUDIO_APPS, MAX_AUDIO_APPS));
        assert!(held.iter().all(|n| n.starts_with("flood")));
    }

    #[test]
    fn a_listener_samples_loudness_until_told_not_to() {
        let l = Listener::idle();
        assert!(l.sample_loudness.load(Ordering::Relaxed));
        assert_eq!(l.loud(), None);
        l.set_sample_loudness(false);
        assert!(!l.sample_loudness.load(Ordering::Relaxed));
        assert_eq!(l.loud(), Some(false));
        l.set_sample_loudness(true);
        assert!(l.sample_loudness.load(Ordering::Relaxed));
        assert_eq!(l.loud(), None);
    }

    #[test]
    fn without_sampling_a_poll_reports_silence_and_forgets_earlier_sound() {
        let l = Listener::idle();
        let mut last_loud = None;
        let mut poll = |sample: bool, hear: &dyn Fn() -> bool| {
            l.loud.store(poll_loud(sample, &mut last_loud, hear), Ordering::Relaxed);
            l.loud()
        };
        assert_eq!(poll(true, &|| true), Some(true));
        assert_eq!(poll(true, &|| false), Some(true));
        assert_eq!(poll(false, &|| panic!("sampled while off")), Some(false));
        assert_eq!(poll(true, &|| false), Some(false));
    }

    #[test]
    fn oversized_pactl_output_is_rejected() {
        assert_eq!(read_capped(&b"abcd"[..], 4).as_deref(), Some("abcd"));
        assert_eq!(read_capped(&b"abcde"[..], 4), None);
    }

    #[test]
    fn silence_and_noise_are_not_loud() {
        let pcm = |v: i16| [v, -v, 3].iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
        assert!(!is_loud(&pcm(12)));
        assert!(is_loud(&pcm(1500)));
        assert!(is_loud(&pcm(-1500)));
    }

    #[test]
    fn children_die_with_the_thread_that_spawned_them() {
        let mut child = thread::spawn(|| die_with_parent(Command::new("sleep").arg("30")).spawn().unwrap()).join().unwrap();
        let st = child.wait().unwrap();
        assert!(!st.success());
    }

    #[test]
    fn parse_output_device_normalizes_default_and_rejects_invalid_sinks() {
        assert_eq!(parse_output_device(""), None);
        assert_eq!(parse_output_device("   "), None);
        assert_eq!(parse_output_device("default"), None);
        assert_eq!(parse_output_device("Default"), None);
        assert_eq!(parse_output_device("  DEFAULT  "), None);
        assert_eq!(parse_output_device("-d"), None);
        assert_eq!(parse_output_device("--device=evil"), None);
        assert_eq!(parse_output_device("sink\nname"), None);
        assert_eq!(parse_output_device("sink\0name"), None);
        assert_eq!(parse_output_device("sink name"), None);
        assert_eq!(parse_output_device("sink\tname"), None);
        assert_eq!(parse_output_device(&"a".repeat(MAX_OUTPUT_DEVICE_LEN + 1)), None);
        let max_valid = "a".repeat(MAX_OUTPUT_DEVICE_LEN);
        assert_eq!(parse_output_device(&max_valid), Some(max_valid));
        assert_eq!(
            parse_output_device("  alsa_output.pci-0000_06_00.6.analog-stereo  "),
            Some("alsa_output.pci-0000_06_00.6.analog-stereo".into())
        );
    }

    #[test]
    fn pacat_args_leaves_default_unchanged_and_uses_equals_form_for_named_sink() {
        let base: Vec<String> = PACAT_BASE_ARGS.into_iter().map(String::from).collect();
        assert_eq!(pacat_args(None), base);
        assert_eq!(pacat_args(Some("")), base);
        assert_eq!(pacat_args(Some("default")), base);
        assert_eq!(pacat_args(Some("--device=other")), base);
        assert_eq!(pacat_args(Some("-s")), base);
        assert_eq!(pacat_args(Some("bad\nsink")), base);

        let mut expected = base;
        expected.push("--device=alsa_output.usb-headset.analog-stereo".into());
        assert_eq!(pacat_args(Some("alsa_output.usb-headset.analog-stereo")), expected);
    }
}

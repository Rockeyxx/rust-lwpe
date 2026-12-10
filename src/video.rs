//! Optional external `ffmpeg` decoder helper for `type = "video"` wallpapers.
//! Spawns single-threaded NV12 raw decoding onto a bounded single-slot frame buffer
//! so zero FFmpeg libraries are linked into `rust-lwpe`.

use crate::vk::R;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub struct VideoFrameSlot {
    pub seq: u64,
    pub bytes: Vec<u8>,
}

pub struct VideoPlayer {
    pub width: u32,
    pub height: u32,
    pub drawn: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    slot: Arc<Mutex<VideoFrameSlot>>,
    thread: Option<JoinHandle<()>>,
}

pub fn available() -> bool {
    find_bin("ffmpeg") && find_bin("ffprobe")
}

pub(crate) fn find_bin(name: &str) -> bool {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .any(|d| d.join(name).is_file())
}

pub fn nv12_plane_sizes(w: u32, h: u32) -> (usize, usize) {
    let w = (w + (w & 1)) as usize;
    let h = (h + (h & 1)) as usize;
    let y = w * h;
    let uv = w * (h / 2);
    (y, uv)
}

/// Scale factors for `video.vert` cover mode so the video fills the output preserving aspect ratio.
pub fn cover_ndc_scale(vid: [f32; 2], out: [f32; 2]) -> [f32; 2] {
    if vid[0] <= 0.0 || vid[1] <= 0.0 || out[0] <= 0.0 || out[1] <= 0.0 {
        return [1.0, 1.0];
    }
    let va = vid[0] / vid[1];
    let oa = out[0] / out[1];
    [(va / oa).max(1.0), (oa / va).max(1.0)]
}

pub fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub fn subfile(path: &Path, start: u64, len: u64) -> String {
    format!("subfile,,start,{start},end,{},,:{}", start + len, path.display())
}

pub fn screen_size(tex: [u32; 2], scale: f32) -> [u32; 2] {
    let s = scale.min(1.0).min(4096.0 / tex[0].max(1) as f32);
    tex.map(|v| {
        let v = ((v as f32 * s).round() as u32).max(2);
        v + (v & 1)
    })
}

pub fn texture_args(input: &str, size: [u32; 2], fps: f32, seek: f32, hw: bool) -> Vec<String> {
    let mut a: Vec<String> = ["-nostdin", "-loglevel", "error"].map(String::from).into();
    if hw {
        a.extend(["-hwaccel", "auto"].map(String::from));
    }
    a.extend(["-stream_loop".into(), "-1".into(), "-ss".into(), seek.to_string(), "-i".into(), input.into()]);
    a.extend(["-an".into(), "-vf".into(), format!("scale={}:{},fps={fps}", size[0], size[1])]);
    a.extend(["-pix_fmt", "nv12", "-f", "rawvideo", "pipe:1"].map(String::from));
    a
}

/// `setpts` goes first so `fps` still caps the retimed stream.
pub fn wallpaper_vf([w, h]: [u32; 2], fps: f32, rate: f32) -> String {
    let mut vf = if rate == 1.0 { format!("fps={fps}") } else { format!("setpts=PTS/{rate},fps={fps}") };
    if w & 1 == 1 || h & 1 == 1 {
        vf += &format!(",pad={}:{}", w + (w & 1), h + (h & 1));
    }
    vf
}

pub fn wallpaper_args(path: &Path, vf: &str) -> Vec<String> {
    let mut a: Vec<String> = ["-nostdin", "-loglevel", "error", "-threads", "1", "-filter_threads", "1", "-stream_loop", "-1", "-i"].map(String::from).into();
    a.push(path.display().to_string());
    a.extend(["-an", "-vf", vf, "-pix_fmt", "nv12", "-f", "rawvideo", "pipe:1"].map(String::from));
    a
}

pub fn convert_args(input: &str, size: [u32; 2], out: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["-nostdin", "-loglevel", "error", "-y", "-i", input, "-an", "-vf"].map(String::from).into();
    a.push(format!("scale={}:{}", size[0], size[1]));
    a.extend(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p", "-movflags", "+faststart", "-f", "mp4"].map(String::from));
    a.push(out.display().to_string());
    a
}

pub fn cache_path(dir: &Path, tex: &str, size: [u32; 2], mtime: u64) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    let id = dir.file_name()?.to_string_lossy();
    let tex: String = tex.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
    Some(base.join("rust-lwpe/video").join(format!("{id}-{tex}-{}x{}-{mtime}.mp4", size[0], size[1])))
}

pub fn probe(input: &str) -> R<(u32, u32, f32)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height:format=duration", "-of", "default=nw=1", input])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("ffprobe: {e}"))?;
    let txt = String::from_utf8_lossy(&out.stdout);
    let get = |k: &str| txt.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')?.trim().parse::<f32>().ok());
    match (get("width"), get("height"), get("duration")) {
        (Some(w), Some(h), Some(d)) if w > 0.0 && h > 0.0 => Ok((w as u32, h as u32, d)),
        _ => Err(format!("ffprobe could not read {input}").into()),
    }
}

pub fn has_audio(path: &Path) -> bool {
    streams(path).0
}

pub fn streams(path: &Path) -> (bool, Option<[u32; 2]>) {
    Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,width,height", "-of", "csv=p=0"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map_or((false, None), |o| parse_streams(&String::from_utf8_lossy(&o.stdout)))
}

fn parse_streams(out: &str) -> (bool, Option<[u32; 2]>) {
    let audio = out.lines().any(|l| l.trim() == "audio" || l.starts_with("audio,"));
    let size = out.lines().find_map(|l| match l.trim().split(',').collect::<Vec<_>>()[..] {
        ["video", w, h] => Some([w.parse().ok()?, h.parse().ok()?]).filter(|s: &[u32; 2]| s[0] > 0 && s[1] > 0),
        _ => None,
    });
    (audio, size)
}

pub fn probe_size(path: &Path) -> R<(u32, u32)> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0:s=x",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffprobe failed on {}", path.display()).into());
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    let line = txt.lines().next().unwrap_or("").trim();
    let (ws, hs) = line.split_once('x').ok_or_else(|| format!("bad ffprobe output: {line}"))?;
    let w: u32 = ws.trim().parse()?;
    let h: u32 = hs.trim().parse()?;
    if w == 0 || h == 0 {
        return Err("video has zero dimensions".into());
    }
    Ok((w, h))
}

impl VideoPlayer {
    pub fn pid(&self) -> Option<i32> {
        self.child.lock().ok()?.as_ref().map(|c| c.id() as i32)
    }

    pub fn open(path: &Path, fps: f32, rate: f32) -> R<Self> {
        let (w, h) = probe_size(path)?;
        let fps_cap = fps.clamp(1.0, 60.0);
        Self::start(&wallpaper_args(path, &wallpaper_vf([w, h], fps_cap, rate)), w + (w & 1), h + (h & 1), fps_cap)
    }

    pub fn open_texture(args: &[String], size: [u32; 2], fps: f32) -> R<Self> {
        Self::start(args, size[0], size[1], fps)
    }

    fn start(args: &[String], w: u32, h: u32, fps: f32) -> R<Self> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(args);
        let (y_sz, uv_sz) = nv12_plane_sizes(w, h);
        let frame_sz = y_sz + uv_sz;
        let mut proc = crate::sound::die_with_parent(&mut cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("ffmpeg spawn: {e}"))?;

        let Some(mut out) = proc.stdout.take() else {
            let _ = proc.kill();
            let _ = proc.wait();
            return Err("ffmpeg stdout missing".into());
        };

        let stop = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(Some(proc)));
        let slot = Arc::new(Mutex::new(VideoFrameSlot { seq: 0, bytes: vec![0u8; frame_sz] }));

        let drawn = Arc::new(AtomicU64::new(now_ms()));
        let drawn_t = Arc::clone(&drawn);
        let stop_t = Arc::clone(&stop);
        let child_t = Arc::clone(&child);
        let slot_t = Arc::clone(&slot);

        let thread = thread::spawn(move || {
            let mut local = vec![0u8; frame_sz];
            let mut seq = 1u64;
            let mut next = Instant::now();
            while !stop_t.load(Ordering::Relaxed) {
                if now_ms().saturating_sub(drawn_t.load(Ordering::Relaxed)) as f32 > 30_000.0 / fps {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                next = next.max(Instant::now());
                thread::sleep(next - Instant::now().min(next));
                next += Duration::from_secs_f32(1.0 / fps);
                if out.read_exact(&mut local).is_err() {
                    break;
                }
                if let Ok(mut g) = slot_t.lock() {
                    std::mem::swap(&mut g.bytes, &mut local);
                    g.seq = seq;
                    seq += 1;
                }
            }
            if let Ok(mut g) = child_t.lock()
                && let Some(mut c) = g.take()
            {
                let _ = c.kill();
                let _ = c.wait();
            }
        });

        Ok(Self { width: w, height: h, drawn, stop, child, slot, thread: Some(thread) })
    }

    pub fn try_copy_if_newer(&self, last_seq: &mut u64, dst: &mut [u8]) -> bool {
        let Ok(g) = self.slot.lock() else { return false };
        if g.seq == 0 || g.seq == *last_seq || dst.len() < g.bytes.len() {
            return false;
        }
        dst[..g.bytes.len()].copy_from_slice(&g.bytes);
        *last_seq = g.seq;
        true
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut g) = self.child.lock()
            && let Some(mut c) = g.take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffprobe_streams_give_audio_and_picture_size() {
        assert_eq!(parse_streams("video,1920,1080\naudio\n"), (true, Some([1920, 1080])));
        assert_eq!(parse_streams("video,1024,576\n"), (false, Some([1024, 576])));
        assert_eq!(parse_streams("audio\n"), (true, None));
        assert_eq!(parse_streams(""), (false, None));
    }

    #[test]
    fn nv12_sizes_even_and_odd() {
        assert_eq!(nv12_plane_sizes(1920, 1080), (1920 * 1080, 1920 * 540));
        assert_eq!(nv12_plane_sizes(1921, 1081), (1922 * 1082, 1922 * 541));
    }

    #[test]
    fn cover_scale_crops_wide_and_tall() {
        assert_eq!(cover_ndc_scale([1920.0, 1080.0], [1920.0, 1080.0]), [1.0, 1.0]);
        let wide = cover_ndc_scale([2560.0, 1080.0], [1920.0, 1080.0]);
        assert!(wide[0] > 1.3 && (wide[1] - 1.0).abs() < 1e-6);
        let tall = cover_ndc_scale([1080.0, 1920.0], [1920.0, 1080.0]);
        assert!((tall[0] - 1.0).abs() < 1e-6 && tall[1] > 3.1);
    }

    #[test]
    fn video_textures_decode_at_screen_size_capped_for_hardware_decoders() {
        assert_eq!(screen_size([7680, 2160], 0.5), [3840, 1080]);
        assert_eq!(screen_size([7680, 2160], 1.0), [4096, 1152]);
        assert_eq!(screen_size([580, 326], 2.0), [580, 326]);
        assert_eq!(screen_size([581, 327], 1.0), [582, 328]);
    }

    #[test]
    fn playback_rate_retimes_frames_before_the_fps_cap() {
        assert_eq!(wallpaper_vf([1920, 1080], 30.0, 1.0), "fps=30");
        assert_eq!(wallpaper_vf([1920, 1080], 30.0, 2.0), "setpts=PTS/2,fps=30");
        assert_eq!(wallpaper_vf([1919, 1080], 30.0, 0.25), "setpts=PTS/0.25,fps=30,pad=1920:1080");
    }

    #[test]
    fn video_wallpapers_are_paced_by_drawing_not_by_the_wall_clock() {
        let a = wallpaper_args(Path::new("/w/v.mp4"), "fps=30");
        assert!(!a.contains(&"-re".to_string()));
        assert!(a.windows(2).any(|w| w == ["-i", "/w/v.mp4"]) && a.windows(2).any(|w| w == ["-vf", "fps=30"]));
    }

    #[test]
    fn video_texture_ffmpeg_commands() {
        let input = subfile(Path::new("/w/scene.pkg"), 100, 50);
        assert_eq!(input, "subfile,,start,100,end,150,,:/w/scene.pkg");
        let live = texture_args(&input, [3840, 1080], 30.0, 12.5, false);
        assert!(live.windows(2).any(|w| w == ["-ss", "12.5"]) && live.windows(2).any(|w| w == ["-i", input.as_str()]));
        assert!(live.windows(2).any(|w| w == ["-vf", "scale=3840:1080,fps=30"]) && !live.contains(&"-re".to_string()));
        assert!(!live.contains(&"-hwaccel".to_string()));
        assert!(texture_args("/c/v.mp4", [3840, 1080], 30.0, 0.0, true).windows(2).any(|w| w == ["-hwaccel", "auto"]));
        let conv = convert_args(&input, [3840, 1080], Path::new("/c/v.part"));
        assert!(conv.windows(2).any(|w| w == ["-vf", "scale=3840:1080"]) && conv.windows(2).any(|w| w == ["-f", "mp4"]));
        assert_eq!(conv.last().map(String::as_str), Some("/c/v.part"));
    }

    #[test]
    fn video_cache_name_tracks_wallpaper_texture_size_and_mtime() {
        let p = cache_path(Path::new("/w/3648491942"), "materials/1月18日.tex", [3840, 1080], 1700000000).unwrap();
        assert!(p.ends_with("rust-lwpe/video/3648491942-materials_1月18日_tex-3840x1080-1700000000.mp4"), "{}", p.display());
    }

    #[test]
    fn has_audio_sees_only_real_sound_tracks() {
        if !available() {
            return;
        }
        let dir = std::env::temp_dir().join("rust_lwpe_has_audio");
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, audio: bool| {
            let out = dir.join(name);
            let mut c = Command::new("ffmpeg");
            c.args(["-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "color=c=black:s=16x16:d=0.2"]);
            if audio {
                c.args(["-f", "lavfi", "-i", "sine=d=0.2"]);
            }
            assert!(c.arg(&out).status().unwrap().success());
            out
        };
        assert!(has_audio(&make("a.mp4", true)));
        assert!(!has_audio(&make("s.mp4", false)));
        assert!(!has_audio(&dir.join("missing.mp4")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_workshop_video_resolution() {
        let p = &crate::ctl::workshop().unwrap_or_default().join("1729449664/KatanaZEROFINAL.mp4");
        if p.is_file() && available() {
            assert_eq!(probe_size(p).unwrap(), (1920, 1080));
        }
    }
}

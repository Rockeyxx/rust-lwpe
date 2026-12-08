//! Optional external `ffmpeg` decoder helper for `type = "video"` wallpapers.
//! Spawns single-threaded NV12 raw decoding onto a bounded single-slot frame buffer
//! so zero FFmpeg libraries are linked into `rust-lwpe`.

use crate::vk::R;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub struct VideoFrameSlot {
    pub seq: u64,
    pub bytes: Vec<u8>,
}

pub struct VideoPlayer {
    pub width: u32,
    pub height: u32,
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
    pub fn open(path: &Path, fps: f32) -> R<Self> {
        let (w, h) = probe_size(path)?;
        let (y_sz, uv_sz) = nv12_plane_sizes(w, h);
        let frame_sz = y_sz + uv_sz;
        let even_w = w + (w & 1);
        let even_h = h + (h & 1);
        let fps_cap = fps.clamp(1.0, 60.0);
        let vf = if even_w == w && even_h == h {
            format!("fps={fps_cap}")
        } else {
            format!("fps={fps_cap},pad={even_w}:{even_h}")
        };

        let mut proc = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-stream_loop",
                "-1",
                "-re",
                "-i",
            ])
            .arg(path)
            .args(["-an", "-vf", &vf, "-pix_fmt", "nv12", "-f", "rawvideo", "pipe:1"])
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

        let stop_t = Arc::clone(&stop);
        let child_t = Arc::clone(&child);
        let slot_t = Arc::clone(&slot);

        let thread = thread::spawn(move || {
            let mut local = vec![0u8; frame_sz];
            let mut seq = 1u64;
            while !stop_t.load(Ordering::Relaxed) {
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

        Ok(Self { width: even_w, height: even_h, stop, child, slot, thread: Some(thread) })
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
    fn probe_workshop_video_resolution() {
        let p = &crate::ctl::workshop().unwrap_or_default().join("1729449664/KatanaZEROFINAL.mp4");
        if p.is_file() && available() {
            assert_eq!(probe_size(p).unwrap(), (1920, 1080));
        }
    }
}

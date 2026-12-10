//! Optional real-time system audio monitor (spawns `parec` only when a scene reads audio).

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const FFT_SIZE: usize = 1024;
const SAMPLE_RATE: u32 = 44100;

#[derive(Clone, Debug)]
pub struct Spectrum {
    pub l64: [f32; 64],
    pub r64: [f32; 64],
    pub l32: [f32; 32],
    pub r32: [f32; 32],
    pub l16: [f32; 16],
    pub r16: [f32; 16],
}

impl Default for Spectrum {
    fn default() -> Self {
        Self { l64: [0.0; 64], r64: [0.0; 64], l32: [0.0; 32], r32: [0.0; 32], l16: [0.0; 16], r16: [0.0; 16] }
    }
}

pub struct AudioMonitor {
    stop: Arc<AtomicBool>,
    target: Arc<Mutex<([f32; 64], [f32; 64])>>,
    child: Arc<Mutex<Option<Child>>>,
    thread: Option<JoinHandle<()>>,
    pub cur: Spectrum,
}

impl AudioMonitor {
    pub fn pid(&self) -> Option<i32> {
        self.child.lock().ok()?.as_ref().map(|c| c.id() as i32)
    }

    /// Start background capture from the default sink monitor via `parec`.
    /// Falls back silently to zeros if `parec` or PulseAudio/PipeWire is unavailable.
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let target = Arc::new(Mutex::new(([0.0; 64], [0.0; 64])));
        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

        let stop_t = Arc::clone(&stop);
        let tgt_t = Arc::clone(&target);
        let child_t = Arc::clone(&child);

        let thread = thread::spawn(move || {
            let Ok(mut proc) = crate::sound::die_with_parent(
                Command::new("parec")
                    .args([
                        "--format=float32le",
                        &format!("--rate={SAMPLE_RATE}"),
                        "--channels=2",
                        "--latency-msec=20",
                        "--device=@DEFAULT_MONITOR@",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null()),
            )
            .spawn()
            else {
                return;
            };
            let Some(mut out) = proc.stdout.take() else {
                let _ = proc.kill();
                let _ = proc.wait();
                return;
            };
            if let Ok(mut g) = child_t.lock() {
                *g = Some(proc);
            }
            let mut raw = vec![0u8; FFT_SIZE * 2 * 4];
            let mut samples = [0.0f32; FFT_SIZE * 2];
            while !stop_t.load(Ordering::Relaxed) {
                if out.read_exact(&mut raw).is_err() {
                    break;
                }
                for (i, ch) in raw.chunks_exact(4).enumerate() {
                    samples[i] = f32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
                }
                let (l64, r64) = spectrum_from_stereo_1024(&samples);
                if let Ok(mut g) = tgt_t.lock() {
                    *g = (l64, r64);
                }
            }
            if let Ok(mut g) = child_t.lock()
                && let Some(mut c) = g.take()
            {
                let _ = c.kill();
                let _ = c.wait();
            }
        });

        Self { stop, target, child, thread: Some(thread), cur: Spectrum::default() }
    }

    pub fn update(&mut self, dt: f32) -> &Spectrum {
        let (tl, tr) = self.target.lock().map(|g| *g).unwrap_or(([0.0; 64], [0.0; 64]));
        let step = (dt * 18.0).clamp(0.05, 0.5);
        for i in 0..64 {
            self.cur.l64[i] = movetowards(self.cur.l64[i], tl[i], step);
            self.cur.r64[i] = movetowards(self.cur.r64[i], tr[i], step);
        }
        downsample_bands(&self.cur.l64, &mut self.cur.l32, &mut self.cur.l16);
        downsample_bands(&self.cur.r64, &mut self.cur.r32, &mut self.cur.r16);
        &self.cur
    }
}

impl Drop for AudioMonitor {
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

fn movetowards(cur: f32, target: f32, max_delta: f32) -> f32 {
    let diff = target - cur;
    if diff.abs() <= max_delta { target } else { cur + diff.signum() * max_delta }
}

fn downsample_bands(b64: &[f32; 64], b32: &mut [f32; 32], b16: &mut [f32; 16]) {
    for i in 0..32 {
        b32[i] = b64[i * 2].max(b64[i * 2 + 1]);
    }
    for i in 0..16 {
        b16[i] = b32[i * 2].max(b32[i * 2 + 1]);
    }
}

/// Convert 1024 interleaved stereo samples (`len == 2048`) to normalized `[0..1]` 64-band L/R spectra.
pub fn spectrum_from_stereo_1024(interleaved: &[f32]) -> ([f32; 64], [f32; 64]) {
    if interleaved.len() < FFT_SIZE * 2 {
        return ([0.0; 64], [0.0; 64]);
    }
    let mut left = [0.0f32; FFT_SIZE];
    let mut right = [0.0f32; FFT_SIZE];
    for i in 0..FFT_SIZE {
        left[i] = interleaved[i * 2];
        right[i] = interleaved[i * 2 + 1];
    }
    (fft_bands_64(&left), fft_bands_64(&right))
}

fn fft_bands_64(samples: &[f32; FFT_SIZE]) -> [f32; 64] {
    let mut re = *samples;
    let mut im = [0.0f32; FFT_SIZE];
    fft_radix2(&mut re, &mut im);

    let mut out = [0.0f32; 64];
    for band in 0..64 {
        let idx = band * 2;
        let mag = re[idx] * re[idx] + im[idx] * im[idx];
        let db = if mag > 1.0 { 0.35 * mag.log10() } else { 0.0 };
        let weight = 2.0 - ((1.0 - band as f32 / 63.0) - 0.5).exp();
        out[band] = (db * weight).clamp(0.0, 1.0);
    }
    out
}

/// In-place unnormalized radix-2 Cooley-Tukey FFT (`len == FFT_SIZE`, power of two).
fn fft_radix2(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE]) {
    let mut j = 0usize;
    for i in 1..FFT_SIZE {
        let mut bit = FFT_SIZE >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= FFT_SIZE {
        let half = len / 2;
        let ang = -std::f32::consts::TAU / len as f32;
        let (w_re_step, w_im_step) = (ang.cos(), ang.sin());
        for start in (0..FFT_SIZE).step_by(len) {
            let (mut w_re, mut w_im) = (1.0f32, 0.0f32);
            for k in 0..half {
                let (u_i, v_i) = (start + k, start + k + half);
                let t_re = re[v_i] * w_re - im[v_i] * w_im;
                let t_im = re[v_i] * w_im + im[v_i] * w_re;
                re[v_i] = re[u_i] - t_re;
                im[v_i] = im[u_i] - t_im;
                re[u_i] += t_re;
                im[u_i] += t_im;
                let nxt = w_re * w_re_step - w_im * w_im_step;
                w_im = w_re * w_im_step + w_im * w_re_step;
                w_re = nxt;
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_gives_zero_spectrum() {
        let buf = [0.0f32; FFT_SIZE * 2];
        let (l, r) = spectrum_from_stereo_1024(&buf);
        assert!(l.iter().all(|&x| x == 0.0));
        assert!(r.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn left_channel_tone_stays_isolated_and_bounded() {
        let mut buf = [0.0f32; FFT_SIZE * 2];
        let target_bin = 10; // band = target_bin / 2 = 5
        for i in 0..FFT_SIZE {
            let phase = std::f32::consts::TAU * (target_bin as f32) * (i as f32) / (FFT_SIZE as f32);
            buf[i * 2] = 0.5 * phase.sin();
        }
        let (l, r) = spectrum_from_stereo_1024(&buf);
        assert!(l[5] > 0.5, "expected peak at band 5, got {}", l[5]);
        assert!(l.iter().all(|&x| (0.0..=1.0).contains(&x)));
        assert!(r.iter().all(|&x| x == 0.0));

        let mut b32 = [0.0; 32];
        let mut b16 = [0.0; 16];
        downsample_bands(&l, &mut b32, &mut b16);
        assert!(b32[2] > 0.5 && b16[1] > 0.5);
    }
}

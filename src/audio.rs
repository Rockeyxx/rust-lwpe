//! Optional real-time system audio monitor (spawns `parec` only when a scene reads audio).

use serde_json::Value;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const FFT_SIZE: usize = 1024;
const SAMPLE_RATE: u32 = 44100;

/// Wallpaper Engine's Audio recording settings defaults and bounds
/// (`audioinputdevice`, `audioinputvolume`, `audioinputthreshold` in `config.json` and `scripts.js`).
pub const DEFAULT_DEVICE: &str = "@DEFAULT_MONITOR@";
pub const DEFAULT_VOLUME: f32 = 50.0;
pub const MAX_VOLUME: f32 = 200.0;
pub const DEFAULT_THRESHOLD: f32 = 0.0;
pub const MAX_THRESHOLD: f32 = 10.0;
/// Verified in `wallpaper64.exe` (`0x14006c75e` -> `0x14049262c`): `audioinputvolume * 0.02f`
/// (`50` -> `1.0x`, `100` -> `2.0x`, `200` -> `4.0x`).
const VOLUME_SCALE: f32 = 0.02;
/// Verified in `wallpaper64.exe` (`0x14006c77b` -> `0x140492608`): `audioinputthreshold * 0.001f`.
const THRESHOLD_SCALE: f32 = 0.001;
const MAX_DEVICE_LEN: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct AudioInputSettings {
    /// PulseAudio/PipeWire source name, or `None` for the default sink monitor (`@DEFAULT_MONITOR@`).
    pub device: Option<String>,
    /// Recording volume on Wallpaper Engine's `0..=200` scale (default `50` = `1.0x`).
    pub volume: f32,
    /// Recording threshold on Wallpaper Engine's `0..=10` scale (default `0` = off).
    pub threshold: f32,
}

impl Default for AudioInputSettings {
    fn default() -> Self {
        Self { device: None, volume: DEFAULT_VOLUME, threshold: DEFAULT_THRESHOLD }
    }
}

fn clamp_f64_to_f32(v: f64, max: f32, default: f32) -> f32 {
    if v.is_finite() { v.clamp(0.0, f64::from(max)) as f32 } else { default }
}

impl AudioInputSettings {
    /// Validate a PulseAudio/PipeWire source name. Returns `None` for unset, `"default"`,
    /// empty/whitespace, leading `'-'`, control chars, or implausibly long names.
    pub fn sanitize_device(raw: Option<&str>) -> Option<String> {
        let s = raw?.trim();
        if s.is_empty()
            || s.eq_ignore_ascii_case("default")
            || s.starts_with('-')
            || s.len() > MAX_DEVICE_LEN
            || s.chars().any(char::is_control)
        {
            return None;
        }
        Some(s.to_string())
    }

    pub fn clamp_volume(v: f32) -> f32 {
        if v.is_finite() { v.clamp(0.0, MAX_VOLUME) } else { DEFAULT_VOLUME }
    }

    pub fn clamp_threshold(v: f32) -> f32 {
        if v.is_finite() { v.clamp(0.0, MAX_THRESHOLD) } else { DEFAULT_THRESHOLD }
    }

    pub fn parse(device: Option<&Value>, volume: Option<&Value>, threshold: Option<&Value>) -> Self {
        Self {
            device: Self::sanitize_device(device.and_then(Value::as_str)),
            volume: volume
                .and_then(Value::as_f64)
                .map_or(DEFAULT_VOLUME, |v| clamp_f64_to_f32(v, MAX_VOLUME, DEFAULT_VOLUME)),
            threshold: threshold
                .and_then(Value::as_f64)
                .map_or(DEFAULT_THRESHOLD, |v| clamp_f64_to_f32(v, MAX_THRESHOLD, DEFAULT_THRESHOLD)),
        }
    }

    pub fn device_arg(&self) -> String {
        let dev = Self::sanitize_device(self.device.as_deref());
        format!("--device={}", dev.as_deref().unwrap_or(DEFAULT_DEVICE))
    }

    pub fn volume_gain(&self) -> f32 {
        Self::clamp_volume(self.volume) * VOLUME_SCALE
    }

    pub fn threshold_gate(&self) -> f32 {
        Self::clamp_threshold(self.threshold) * THRESHOLD_SCALE
    }
}

pub fn parec_args(settings: &AudioInputSettings) -> Vec<String> {
    vec![
        "--format=float32le".to_string(),
        format!("--rate={SAMPLE_RATE}"),
        "--channels=2".to_string(),
        "--latency-msec=20".to_string(),
        settings.device_arg(),
    ]
}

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

    /// Start background capture from the configured PulseAudio/PipeWire source (or default sink
    /// monitor) via `parec`. Falls back silently to zeros if `parec` or the server is unavailable.
    pub fn start(settings: &AudioInputSettings) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let target = Arc::new(Mutex::new(([0.0; 64], [0.0; 64])));
        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

        let stop_t = Arc::clone(&stop);
        let tgt_t = Arc::clone(&target);
        let child_t = Arc::clone(&child);
        let args = parec_args(settings);
        let gain = settings.volume_gain();
        let gate = settings.threshold_gate();

        let thread = thread::spawn(move || {
            let Ok(mut proc) = crate::sound::die_with_parent(
                Command::new("parec")
                    .args(&args)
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
                for (i, ch) in raw.as_chunks::<4>().0.iter().enumerate() {
                    let s = f32::from_le_bytes(*ch);
                    samples[i] = if s.is_finite() { s } else { 0.0 };
                }
                let (l64, r64) = spectrum_from_stereo_1024_with_settings(&samples, gain, gate);
                if let Ok(mut g) = tgt_t.lock() {
                    *g = (l64, r64);
                }
            }
            if let Ok(mut g) = tgt_t.lock() {
                *g = ([0.0; 64], [0.0; 64]);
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

/// Convert 1024 interleaved stereo samples (`len == 2048`) to normalized `[0..1]` 64-band L/R spectra,
/// applying linear recording `gain` (WE `audioinputvolume * 0.02`, so `50` -> `1.0`) and peak
/// threshold gating `gate` (WE `audioinputthreshold * 0.001`).
pub fn spectrum_from_stereo_1024_with_settings(interleaved: &[f32], gain: f32, gate: f32) -> ([f32; 64], [f32; 64]) {
    if interleaved.len() < FFT_SIZE * 2 {
        return ([0.0; 64], [0.0; 64]);
    }
    let gain = if gain.is_finite() { gain.clamp(0.0, MAX_VOLUME * VOLUME_SCALE) } else { 1.0 };
    let gate = if gate.is_finite() { gate.clamp(0.0, MAX_THRESHOLD * THRESHOLD_SCALE) } else { 0.0 };
    if gain <= 0.0 {
        return ([0.0; 64], [0.0; 64]);
    }
    let mut left = [0.0f32; FFT_SIZE];
    let mut right = [0.0f32; FFT_SIZE];
    let mut peak = 0.0f32;
    for i in 0..FFT_SIZE {
        let l = interleaved[i * 2];
        let r = interleaved[i * 2 + 1];
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        left[i] = l;
        right[i] = r;
        if gate > 0.0 {
            peak = peak.max(l.abs()).max(r.abs());
        }
    }
    if gate > 0.0 && peak < gate {
        return ([0.0; 64], [0.0; 64]);
    }
    let mut l64 = fft_bands_64(&left);
    let mut r64 = fft_bands_64(&right);
    apply_gain(&mut l64, gain);
    apply_gain(&mut r64, gain);
    (l64, r64)
}

fn apply_gain(bands: &mut [f32; 64], gain: f32) {
    for x in bands.iter_mut() {
        let v = *x * gain;
        *x = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    }
}

/// Convert 1024 interleaved stereo samples (`len == 2048`) to normalized `[0..1]` 64-band L/R spectra.
pub fn spectrum_from_stereo_1024(interleaved: &[f32]) -> ([f32; 64], [f32; 64]) {
    spectrum_from_stereo_1024_with_settings(interleaved, 1.0, 0.0)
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

    fn stereo_tone(bin: usize, amp: f32) -> [f32; FFT_SIZE * 2] {
        let mut buf = [0.0f32; FFT_SIZE * 2];
        for i in 0..FFT_SIZE {
            let phase = std::f32::consts::TAU * (bin as f32) * (i as f32) / (FFT_SIZE as f32);
            buf[i * 2] = amp * phase.sin();
        }
        buf
    }

    #[test]
    fn volume_scaling_matches_wallpaper_engine_gain_curve() {
        let buf = stereo_tone(10, 0.25);
        let (base_l, _) = spectrum_from_stereo_1024(&buf);
        assert!(base_l[5] > 0.1 && base_l[5] < 1.0);

        let default_s = AudioInputSettings::default();
        assert_eq!(default_s.volume, 50.0);
        assert!((default_s.volume_gain() - 1.0).abs() < 1e-6);
        let (def_l, _) = spectrum_from_stereo_1024_with_settings(&buf, default_s.volume_gain(), default_s.threshold_gate());
        assert_eq!(def_l, base_l);

        let (zero_l, zero_r) = spectrum_from_stereo_1024_with_settings(&buf, 0.0, 0.0);
        assert!(zero_l.iter().all(|&x| x == 0.0) && zero_r.iter().all(|&x| x == 0.0));

        let half_gain = AudioInputSettings { volume: 25.0, ..default_s.clone() }.volume_gain();
        let (half_l, _) = spectrum_from_stereo_1024_with_settings(&buf, half_gain, 0.0);
        assert!((half_l[5] - base_l[5] * 0.5).abs() < 1e-6);

        let double_gain = AudioInputSettings { volume: 100.0, ..default_s.clone() }.volume_gain();
        let (dbl_l, _) = spectrum_from_stereo_1024_with_settings(&buf, double_gain, 0.0);
        assert!((dbl_l[5] - (base_l[5] * 2.0).min(1.0)).abs() < 1e-6);

        let max_gain = AudioInputSettings { volume: 200.0, ..default_s }.volume_gain();
        assert!((max_gain - 4.0).abs() < 1e-6);
        let (max_l, _) = spectrum_from_stereo_1024_with_settings(&buf, max_gain, 0.0);
        assert!(max_l.iter().all(|&x| (0.0..=1.0).contains(&x) && x.is_finite()));
    }

    #[test]
    fn threshold_gates_signals_strictly_below_gate() {
        // Exact peak of 0.005 (threshold 5.0 -> gate 0.005).
        let mut buf = [0.0f32; FFT_SIZE * 2];
        // Build a signal that exceeds the FFT log10(mag > 1.0) floor while keeping peak controlled.
        // At FFT_SIZE = 1024, amplitude 0.005 yields bin mag ~ (0.005 * 512)^2 = 6.55 > 1.0.
        for i in 0..FFT_SIZE {
            let phase = std::f32::consts::TAU * 10.0 * (i as f32) / (FFT_SIZE as f32);
            buf[i * 2] = 0.005 * phase.sin();
        }
        let peak = buf.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.0049 && peak <= 0.005);

        let (open_l, _) = spectrum_from_stereo_1024_with_settings(&buf, 1.0, 0.0);
        assert!(open_l[5] > 0.0, "expected audible bin above FFT floor, got {}", open_l[5]);

        // Below gate -> zeroed completely.
        let (below_l, below_r) = spectrum_from_stereo_1024_with_settings(&buf, 1.0, peak + 0.0001);
        assert!(below_l.iter().all(|&x| x == 0.0) && below_r.iter().all(|&x| x == 0.0));

        // Exactly at gate -> passes through (matches WE `comiss xmm5, xmm4; jbe`).
        let (at_l, _) = spectrum_from_stereo_1024_with_settings(&buf, 1.0, peak);
        assert_eq!(at_l, open_l);

        // Above gate -> passes through.
        let (above_l, _) = spectrum_from_stereo_1024_with_settings(&buf, 1.0, peak * 0.5);
        assert_eq!(above_l, open_l);

        // Right-channel-only signal above gate must not be falsely zeroed.
        let mut right_buf = [0.0f32; FFT_SIZE * 2];
        for i in 0..FFT_SIZE {
            right_buf[i * 2 + 1] = buf[i * 2];
        }
        let (rl, rr) = spectrum_from_stereo_1024_with_settings(&right_buf, 1.0, peak);
        assert!(rl.iter().all(|&x| x == 0.0));
        assert_eq!(rr, open_l);
    }

    #[test]
    fn non_finite_samples_and_params_stay_bounded() {
        let mut buf = stereo_tone(10, 0.5);
        buf[0] = f32::NAN;
        buf[1] = f32::INFINITY;
        buf[2] = f32::NEG_INFINITY;
        let (l, r) = spectrum_from_stereo_1024_with_settings(&buf, f32::NAN, f32::INFINITY);
        assert!(l.iter().chain(r.iter()).all(|&x| x.is_finite() && (0.0..=1.0).contains(&x)));
        assert_eq!(AudioInputSettings::clamp_volume(f32::NAN), DEFAULT_VOLUME);
        assert_eq!(AudioInputSettings::clamp_volume(-5.0), 0.0);
        assert_eq!(AudioInputSettings::clamp_volume(999.0), MAX_VOLUME);
        assert_eq!(AudioInputSettings::clamp_threshold(f32::INFINITY), DEFAULT_THRESHOLD);
        assert_eq!(AudioInputSettings::clamp_threshold(-1.0), 0.0);
        assert_eq!(AudioInputSettings::clamp_threshold(99.0), MAX_THRESHOLD);
    }

    #[test]
    fn parec_args_and_device_validation_reject_invalid_sources() {
        let default_args = parec_args(&AudioInputSettings::default());
        assert_eq!(
            default_args,
            ["--format=float32le", "--rate=44100", "--channels=2", "--latency-msec=20", "--device=@DEFAULT_MONITOR@"]
        );

        let custom = AudioInputSettings { device: Some("alsa_output.pci.monitor".into()), ..Default::default() };
        assert_eq!(parec_args(&custom).last().map(String::as_str), Some("--device=alsa_output.pci.monitor"));

        let long = "a".repeat(MAX_DEVICE_LEN + 1);
        for bad in ["", "   ", "default", "DEFAULT", "--rate=8000", "-d", "bad\nsource", "bad\0source", long.as_str()] {
            assert_eq!(AudioInputSettings::sanitize_device(Some(bad)), None, "{bad:?}");
            let s = AudioInputSettings { device: Some(bad.into()), ..Default::default() };
            assert_eq!(s.device_arg(), "--device=@DEFAULT_MONITOR@", "{bad:?}");
        }
    }

    #[test]
    fn audio_input_parse_clamps_and_falls_back_on_invalid_json() {
        let s = AudioInputSettings::parse(
            Some(&serde_json::json!("  sink.monitor  ")),
            Some(&serde_json::json!(150)),
            Some(&serde_json::json!(2.5)),
        );
        assert_eq!(s.device.as_deref(), Some("sink.monitor"));
        assert_eq!(s.volume, 150.0);
        assert_eq!(s.threshold, 2.5);
        assert!((s.threshold_gate() - 0.0025).abs() < 1e-6);

        let bad = AudioInputSettings::parse(
            Some(&serde_json::json!("--evil")),
            Some(&serde_json::json!(999)),
            Some(&serde_json::json!(-3)),
        );
        assert_eq!(bad, AudioInputSettings { device: None, volume: 200.0, threshold: 0.0 });

        let wrong_types = AudioInputSettings::parse(
            Some(&serde_json::json!(42)),
            Some(&serde_json::json!("loud")),
            Some(&serde_json::json!(true)),
        );
        assert_eq!(wrong_types, AudioInputSettings::default());

        let huge = AudioInputSettings::parse(None, Some(&serde_json::json!(1e300)), Some(&serde_json::json!(1e300)));
        assert_eq!(huge, AudioInputSettings { device: None, volume: MAX_VOLUME, threshold: MAX_THRESHOLD });
    }
}

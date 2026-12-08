use crate::scene::{Assets, Sound};
use std::path::{Path, PathBuf};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub struct Player {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Player {
    pub fn start(sounds: &[Sound], assets: &Assets, master: f32) -> Option<Player> {
        if sounds.is_empty() {
            return None;
        }
        if !crate::video::find_bin("ffmpeg") || !crate::video::find_bin("pacat") {
            eprintln!("rust-lwpe: sound needs ffmpeg and pacat on PATH");
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let threads = sounds
            .iter()
            .filter_map(|s| {
                let files: Vec<PathBuf> = s.files.iter().filter_map(|f| cache_file(assets, f)).collect();
                if files.is_empty() {
                    return None;
                }
                let (stop, s, vol) = (Arc::clone(&stop), s.clone(), s.volume * master);
                Some(thread::spawn(move || play(&s, &files, vol, &stop)))
            })
            .collect();
        Some(Player { stop, threads })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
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

fn ffmpeg_args(file: &Path, volume: f32, looped: bool) -> Vec<String> {
    let mut a: Vec<String> = ["-nostdin", "-loglevel", "error"].map(String::from).to_vec();
    if looped {
        a.extend(["-stream_loop", "-1"].map(String::from));
    }
    a.extend(["-i".into(), file.display().to_string(), "-af".into(), format!("volume={volume}")]);
    a.extend(["-f", "s16le", "-ac", "2", "-ar", "48000", "-"].map(String::from));
    a
}

fn play(s: &Sound, files: &[PathBuf], volume: f32, stop: &AtomicBool) {
    let mut seed = Instant::now().elapsed().subsec_nanos() as u64 ^ std::process::id() as u64;
    let mut rand = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as f32 / (1u64 << 31) as f32
    };
    let mut i = 0;
    while !stop.load(Ordering::Relaxed) {
        let looped = s.mode == "loop" && files.len() == 1;
        let file = if s.mode == "random" { &files[(rand() * files.len() as f32) as usize % files.len()] } else { &files[i % files.len()] };
        if !run_once(file, volume, looped, stop) || s.mode == "single" {
            return;
        }
        i += 1;
        if s.mode == "random" {
            let wait = Instant::now() + Duration::from_secs_f32(s.mintime + rand() * (s.maxtime - s.mintime).max(0.0));
            while Instant::now() < wait && !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

unsafe extern "C" {
    fn prctl(option: i32, ...) -> i32;
}

fn die_with_parent(cmd: &mut Command) -> &mut Command {
    unsafe { cmd.pre_exec(|| if prctl(1, 9u64) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }) }
}

fn run_once(file: &Path, volume: f32, looped: bool, stop: &AtomicBool) -> bool {
    let spawn = |cmd: &mut Command| die_with_parent(cmd.stderr(Stdio::null())).spawn().ok();
    let Some(mut dec) = spawn(Command::new("ffmpeg").args(ffmpeg_args(file, volume, looped)).stdin(Stdio::null()).stdout(Stdio::piped())) else { return false };
    let Some(pcm) = dec.stdout.take() else { return end(&mut [dec]) };
    let Some(sink) = spawn(
        Command::new("pacat")
            .args(["--raw", "--format=s16le", "--rate=48000", "--channels=2", "--client-name=rust-lwpe", "--stream-name=wallpaper"])
            .stdin(Stdio::from(pcm))
            .stdout(Stdio::null()),
    ) else { return end(&mut [dec]) };
    let mut procs = [dec, sink];
    while !stop.load(Ordering::Relaxed) {
        if let Ok(Some(st)) = procs[1].try_wait() {
            let _ = procs[0].wait();
            return st.success();
        }
        thread::sleep(Duration::from_millis(100));
    }
    end(&mut procs)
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
    fn decode_command_loops_and_scales_volume() {
        let looped = ffmpeg_args(Path::new("/c/a.mp3"), 0.25, true);
        assert!(looped.windows(2).any(|w| w == ["-stream_loop", "-1"]));
        assert!(looped.iter().any(|a| a == "volume=0.25"));
        assert!(!ffmpeg_args(Path::new("/c/a.mp3"), 1.0, false).iter().any(|a| a == "-stream_loop"));
    }

    #[test]
    fn children_die_with_the_thread_that_spawned_them() {
        let mut child = thread::spawn(|| die_with_parent(Command::new("sleep").arg("30")).spawn().unwrap()).join().unwrap();
        let st = child.wait().unwrap();
        assert!(!st.success());
    }
}

mod audio;
mod camera_path;
mod ctl;
mod dbus;
mod engine;
mod hotkeys;
mod mdl;
mod media;
mod particles;
mod pkg;
mod playlist;
mod profile;
mod render;
mod scene;
mod screens;
mod script;
mod shader;
mod sound;
mod split;
mod tex;
mod text;
mod timeline;
mod tray;
mod video;
mod vk;
mod web;
mod wl;

use ash::vk as ffi;
use vk::R;

const USAGE: &str = "usage: rust-lwpe <command>
  list [--json]                 Workshop items (no daemon needed)
  play <id|folder> [--output NAME]   tell the daemon to play a wallpaper (on one screen)
  playlist <name> [--output NAME]   tell the daemon to play a saved playlist (on one screen)
  profile <name>                load a saved display and wallpaper profile
  stop [--output NAME]          tell the daemon to show nothing (on one screen)
  pause [on|off|toggle] [--output NAME]   pause or resume wallpapers (default: toggle)
  mute [on|off|toggle] [--output NAME]    mute or unmute wallpaper sound (default: toggle)
  recording [on|off|toggle]     turn audio recording for sound-reactive wallpapers on or off (default: toggle)
  copy <FROM> <TO>              copy a display's wallpaper and playlist to another display
  swap <A> <B>                  swap two displays' wallpapers and playlists
  flip [on|off|toggle] --output NAME   flip a duplicate (clone) display horizontally (default: toggle)
  split <NAME> <CxR|off>        split a monitor into an equal grid of regions (1..=4 per axis) or unsplit
  split <NAME> <v|h> <POSITION>   split a monitor or a region (DP-1#2) at a vertical or horizontal line (0.05 to 0.95, or 30%)
  split <NAME> <move POSITION|remove>   move or remove a monitor's first line, or the line beside a region
  next [--output NAME]          play the next wallpaper (in the playlist or library)
  status [--json]               what the daemon is playing, its memory
  quit                          stop the daemon
  autostart [on|off]            start the daemon at login (no argument: show on/off)
  daemon [--output NAME] [--fps N] [--layer background|bottom|above]   run the background service
  run <id|folder> [--output NAME] [--fps N] [--layer background|bottom|above] [--window] [--size WxH]   play in the foreground (testing)
  --settings                    open the desktop app on its Settings
  inspect <scene.pkg>           print a package index and texture headers
  spike [--output NAME] [--layer background|bottom|above]         step-2 floor: clear the layer once";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let settings = ctl::load_settings();
    let json = args.iter().any(|a| a == "--json");
    let output = opt(&args, "--output").or_else(|| settings.output.clone());
    let fps: f32 = opt(&args, "--fps").and_then(|s| s.parse().ok()).unwrap_or(settings.fps);
    let layer = match opt(&args, "--layer") {
        Some(s) => match wl::LayerLevel::parse(&s) {
            Some(l) => l,
            None => {
                eprintln!("rust-lwpe: invalid --layer {s:?} (expected background, bottom or above)");
                std::process::exit(2);
            }
        },
        None => settings.layer_level(),
    };
    let arg1 = args.get(1).map(String::as_str);
    if matches!(args.first().map(String::as_str), Some("daemon" | "run" | "spike"))
        && std::env::var_os("RUST_LWPE_GPU").is_none()
        && settings.discrete_gpu
    {
        unsafe { std::env::set_var("RUST_LWPE_GPU", "discrete"); }
    }
    let res = match (args.first().map(String::as_str), arg1) {
        (Some("list"), _) => {
            ctl::list(json);
            Ok(())
        }
        (Some("play"), Some(id)) => ctl::send(format!("play {id} {}", opt(&args, "--output").unwrap_or_default()).trim_end(), json),
        (Some("playlist"), Some(name)) => ctl::send(&format!("playlist {} {name}", opt(&args, "--output").unwrap_or("-".into())), json),
        (Some("profile"), _) => match profile_cmd(&args) {
            Ok(cmd) => ctl::send(&cmd, json),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some("stop"), _) => ctl::send(format!("stop {}", opt(&args, "--output").unwrap_or_default()).trim_end(), json),
        (Some(c @ ("pause" | "mute")), _) => match toggle_cmd(c, &args) {
            Ok(cmd) => ctl::send(&cmd, json),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some("recording"), _) => match recording_cmd(&args) {
            Ok(cmd) => ctl::send(&cmd, json),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some("flip"), _) => match flip_cmd(&args) {
            Ok(cmd) => ctl::send(&cmd, json),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some("split"), _) => match split_cmd(&args) {
            Ok(cmd) => ctl::send(&cmd, json),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some(c @ ("copy" | "swap")), _) => match pair_cmd(c, &args) {
            Ok(cmd) => ctl::send(&cmd, json),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some("next"), _) => match next_cmd(&args) {
            Ok(cmd) => ctl::send(&cmd, json),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some(c @ ("status" | "quit")), _) => ctl::send(c, json),
        (Some("daemon"), _) => match reject_daemon_window_flags(&args) {
            Ok(()) => ctl::daemon(output.as_deref(), fps, layer, &settings),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some("run"), Some(id)) => match parse_run_opts(&args) {
            Ok(opts) => run(id, output.as_deref(), fps, layer, &settings, opts),
            Err(e) => {
                eprintln!("rust-lwpe: {e}");
                std::process::exit(2);
            }
        },
        (Some("autostart"), a) => ctl::autostart(a),
        (Some("--settings"), _) => open_settings(),
        (Some("inspect"), Some(p)) => inspect(std::path::Path::new(p)),
        (Some("spike"), _) => spike(output.as_deref(), layer),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = res {
        eprintln!("rust-lwpe: {e}");
        std::process::exit(1);
    }
}

/// The AppImage hands every argument to this program, so `--settings` is passed on to the desktop app.
fn open_settings() -> R<()> {
    use std::os::unix::process::CommandExt;
    let gui = tray::gui_path(std::env::current_exe().ok().as_deref());
    let e = std::process::Command::new(&gui).arg("--settings").exec();
    Err(format!("cannot start {}: {e}", gui.display()).into())
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn toggle_cmd(cmd: &str, args: &[String]) -> Result<String, String> {
    let (mut mode, mut output, mut i) = (None, None, 1);
    while i < args.len() {
        match args[i].as_str() {
            "--output" => {
                let Some(val) = args.get(i + 1) else {
                    return Err(format!("{cmd}: --output requires a screen name"));
                };
                output = Some(val.as_str());
                i += 2;
            }
            "--json" => i += 1,
            a if mode.is_none() => {
                mode = Some(a);
                i += 1;
            }
            a => return Err(format!("{cmd}: unexpected argument {a:?}")),
        }
    }
    let t = ctl::Switch::parse(mode).ok_or_else(|| format!("{cmd} takes on, off or toggle, not {:?}", mode.unwrap_or_default()))?;
    Ok(match output {
        Some(out) => format!("{cmd} {} {out}", t.as_str()),
        None => format!("{cmd} {}", t.as_str()),
    })
}

fn recording_cmd(args: &[String]) -> Result<String, String> {
    if args.iter().any(|a| a == "--output" || a.starts_with("--output=")) {
        return Err("recording applies to every screen and takes no --output".into());
    }
    toggle_cmd("recording", args)
}

fn flip_cmd(args: &[String]) -> Result<String, String> {
    let cmd = toggle_cmd("flip", args)?;
    if cmd.split_whitespace().count() < 3 {
        return Err("flip: --output requires a screen name".into());
    }
    Ok(cmd)
}

fn split_cmd(args: &[String]) -> Result<String, String> {
    let (mut words, mut output, mut i) = (Vec::new(), None, 1);
    while i < args.len() {
        match args[i].as_str() {
            "--output" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("split: --output requires a screen name".into());
                };
                output = Some(val.as_str());
                i += 2;
            }
            "--json" => i += 1,
            a => {
                words.push(a);
                i += 1;
            }
        }
    }
    // The target is the first word unless `--output` names it.
    if output.is_none() && words.len() > 1 {
        output = Some(words.remove(0));
    }
    if words.is_empty() {
        return Err(format!("usage: rust-lwpe split <NAME> <{}>", split::EDIT_USAGE));
    }
    let edit = split::Edit::parse(&words)?;
    let Some(out) = output.filter(|s| !s.chars().any(char::is_whitespace) && split::Target::parse(s).is_some()) else {
        return Err("split: a screen name is required, such as DP-1, or region DP-1#2".into());
    };
    Ok(format!("split {edit} {out}"))
}

fn pair_cmd(cmd: &str, args: &[String]) -> Result<String, String> {
    let mut screens = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => i += 1,
            a if a.is_empty() || a.chars().any(char::is_whitespace) => {
                return Err(format!("{cmd}: invalid screen name {a:?}"));
            }
            a => {
                screens.push(a);
                i += 1;
            }
        }
    }
    if screens.len() != 2 {
        return Err(format!("usage: rust-lwpe {cmd} <from> <to>"));
    }
    if screens[0] == screens[1] {
        return Err(format!("cannot {cmd} a display {} itself", if cmd == "copy" { "to" } else { "with" }));
    }
    Ok(format!("{cmd} {} {}", screens[0], screens[1]))
}

fn next_cmd(args: &[String]) -> Result<String, String> {
    let (mut output, mut i) = (None, 1);
    while i < args.len() {
        match args[i].as_str() {
            "--output" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("next: --output requires a screen name".into());
                };
                output = Some(val.as_str());
                i += 2;
            }
            "--json" => i += 1,
            a => return Err(format!("next: unexpected argument {a:?}")),
        }
    }
    Ok(match output {
        Some(out) => format!("next {out}"),
        None => "next".into(),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct RunOpts {
    window: bool,
    size: (u32, u32),
}

fn parse_window_size(s: &str) -> Result<(u32, u32), String> {
    let Some((w, h)) = s.split_once(['x', 'X']) else {
        return Err(format!("invalid --size {s:?} (expected WxH, e.g. 1280x720)"));
    };
    let parse_side = |v: &str| -> Result<u32, String> {
        let n: u32 = v.parse().map_err(|_| format!("invalid --size {s:?} (expected WxH, e.g. 1280x720)"))?;
        if !(wl::MIN_WINDOW_SIZE..=wl::MAX_WINDOW_SIZE).contains(&n) {
            return Err(format!(
                "invalid --size {s:?} (each side must be {}..={})",
                wl::MIN_WINDOW_SIZE,
                wl::MAX_WINDOW_SIZE
            ));
        }
        Ok(n)
    };
    Ok((parse_side(w)?, parse_side(h)?))
}

fn parse_run_opts(args: &[String]) -> Result<RunOpts, String> {
    let mut window = false;
    let mut size = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--window" => {
                window = true;
                i += 1;
            }
            "--size" => {
                let Some(val) = args.get(i + 1) else {
                    return Err("run: --size requires WxH (e.g. 1280x720)".into());
                };
                size = Some(parse_window_size(val)?);
                i += 2;
            }
            "--output" | "--fps" | "--layer" => i += 2,
            _ => i += 1,
        }
    }
    if size.is_some() && !window {
        return Err("run: --size requires --window".into());
    }
    Ok(RunOpts { window, size: size.unwrap_or(wl::DEFAULT_WINDOW_SIZE) })
}

fn reject_daemon_window_flags(args: &[String]) -> Result<(), String> {
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--window" | "--size" => return Err("daemon: --window and --size are only supported with `run`".into()),
            "--output" | "--fps" | "--layer" => i += 2,
            _ => i += 1,
        }
    }
    Ok(())
}

fn window_title(id: &str, dir: &std::path::Path) -> String {
    let (_, _, title) = ctl::project_meta(dir);
    let title = title.trim();
    if title.is_empty() {
        format!("rust-lwpe - {id}")
    } else {
        format!("rust-lwpe - {title}")
    }
}

fn profile_cmd(args: &[String]) -> Result<String, String> {
    let (mut name, mut literal, mut i) = (None, false, 1);
    while i < args.len() {
        match args[i].as_str() {
            "--" if !literal => {
                literal = true;
                i += 1;
            }
            "--json" if !literal => i += 1,
            a if name.is_none() => {
                name = Some(a);
                i += 1;
            }
            a => return Err(format!("profile: unexpected argument {a:?}")),
        }
    }
    let Some(name) = name else {
        return Err("usage: rust-lwpe profile <name>".into());
    };
    if !profile::valid_name(name) {
        return Err(format!("{name:?}: not a profile name"));
    }
    Ok(format!("profile {name}"))
}

struct TempPropsFile(std::path::PathBuf);

impl Drop for TempPropsFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_temp_props(id: &str, overrides: &std::collections::HashMap<String, serde_json::Value>) -> R<Option<TempPropsFile>> {
    use std::os::unix::fs::OpenOptionsExt;
    if overrides.is_empty() {
        return Ok(None);
    }
    let safe_id: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(64)
        .collect();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("rust-lwpe-web-props-{safe_id}-{}-{nanos}.json", std::process::id()));
    let bytes = serde_json::to_vec(overrides)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let tmp = TempPropsFile(path);
    std::io::Write::write_all(&mut file, &bytes)?;
    Ok(Some(tmp))
}

fn run_web_window(id: &str, dir: &std::path::Path, sound_cfg: &ctl::Settings, size: (u32, u32)) -> R<()> {
    let content = ctl::content_dir(dir);
    let html = web::resolve_web_html(dir)?;
    let overrides = ctl::load_wallpaper_props(dir);
    let volume = ctl::volume(&overrides);
    let grade = ctl::grade(&overrides, ctl::assets().as_deref());
    let custom_sound = ctl::custom_sound(&overrides);
    let dirs = web::dir_props(&content, &overrides);
    let props_file = write_temp_props(id, &overrides)?;
    let web_volume = if custom_sound.is_some() { 0.0 } else { volume };
    let mut child = web::spawn_window(
        &html,
        size,
        props_file.as_ref().map(|p| p.0.as_path()),
        web_volume,
        &grade,
        &dirs,
        sound_cfg.audio_output_device.as_deref(),
    )?;
    if sound_cfg.muted || custom_sound.is_some() {
        web::set_muted(&mut child, true);
    }
    let mut custom_player = if !sound_cfg.muted {
        custom_sound.and_then(|path| {
            let tracks = sound::video_track(&path);
            sound::Player::start(&tracks, volume, &std::collections::HashMap::new(), sound_cfg.audio_output_device.as_deref())
        })
    } else {
        None
    };
    let res = match child.wait() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("web helper exited with {status}").into()),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("web helper wait: {e}").into())
        }
    };
    if let Some(p) = custom_player.as_mut() {
        p.stop(-1);
    }
    drop(props_file);
    res
}

fn run(id: &str, output: Option<&str>, fps: f32, layer: wl::LayerLevel, sound: &ctl::Settings, opts: RunOpts) -> R<()> {
    let dir = ctl::resolve(id)?;
    sound.process_priority.apply();
    if opts.window && ctl::project_meta(&dir).0 == "web" {
        return run_web_window(id, &dir, sound, opts.size);
    }
    let (mut eng, rules) = if opts.window {
        let title = window_title(id, &dir);
        let rules = ctl::Rules {
            focused: ctl::Action::Run,
            maximized: ctl::Action::Run,
            fullscreen: ctl::Action::Run,
            audio: ctl::Action::Run,
            battery: ctl::Action::Run,
            sleep: ctl::Action::Run,
        };
        (engine::Engine::new_window(&title, opts.size)?, rules)
    } else {
        (engine::Engine::new(output, layer, &sound.displays, sound.playback_each)?, sound.rules)
    };
    eng.set_fps(fps);
    if !opts.window {
        eng.set_application_rules(sound.application_rules.clone());
        eng.pause_vram = sound.pause_vram;
    }
    eng.set_sound(sound.muted, rules);
    eng.audio_output_device = sound.audio_output_device.clone();
    eng.post_processing = sound.post_processing;
    eng.texture_resolution = sound.resolution;
    eng.msaa = sound.msaa;
    eng.shadow_quality = sound.shadows;
    eng.shadow_pcss = sound.pcss;
    eng.ssao = sound.ssao;
    eng.volumetrics = sound.volumetrics;
    eng.reflection = sound.reflection;
    media::set_blocklist(&sound.media_blocklist);
    eng.audio_input = sound.audio_input.clone();
    eng.load(None, &dir, ctl::assets().as_deref())?;
    while !eng.window_closed() {
        let sleep = eng.tick(fps)?;
        if eng.window_closed() {
            break;
        }
        std::thread::sleep(sleep);
    }
    Ok(())
}

/// Step 2 floor: clear the background layer once, then sleep on the Wayland socket.
fn spike(output: Option<&str>, level: wl::LayerLevel) -> R<()> {
    let mut wl = wl::Wl::connect(level)?;
    let id = wl.pick(output)?;
    let screen = wl.surface(id)?.ok_or("layer surface closed by compositor")?;
    let (w, h) = wl.configured(&screen).unwrap();
    let (gpu, surface) = vk::Gpu::new(wl.display_ptr(), screen.ptr())?;
    eprintln!("gpu: {} surface {w}x{h}", gpu.name);
    let sc = vk::Swapchain::new(&gpu, surface, w, h)?;
    let d = &gpu.device;
    unsafe {
        let acquired = d.create_semaphore(&ffi::SemaphoreCreateInfo::default(), None)?;
        let rendered = d.create_semaphore(&ffi::SemaphoreCreateInfo::default(), None)?;
        let (idx, _) = gpu.swap_fn.acquire_next_image(sc.swapchain, u64::MAX, acquired, ffi::Fence::null())?;
        let img = sc.images[idx as usize];
        let cb = d.allocate_command_buffers(&ffi::CommandBufferAllocateInfo::default().command_pool(gpu.pool).command_buffer_count(1))?[0];
        d.begin_command_buffer(cb, &ffi::CommandBufferBeginInfo::default())?;
        vk::barrier(d, cb, img, ffi::ImageLayout::UNDEFINED, ffi::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
        let color = ffi::ClearColorValue { float32: [0.1, 0.2, 0.4, 1.0] };
        d.cmd_clear_color_image(cb, img, ffi::ImageLayout::TRANSFER_DST_OPTIMAL, &color, &[vk::color_range(1)]);
        vk::barrier(d, cb, img, ffi::ImageLayout::TRANSFER_DST_OPTIMAL, ffi::ImageLayout::PRESENT_SRC_KHR, 1);
        d.end_command_buffer(cb)?;
        let (waits, stages, cbs, sigs) = ([acquired], [ffi::PipelineStageFlags::TRANSFER], [cb], [rendered]);
        d.queue_submit(
            gpu.queue,
            &[ffi::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cbs).signal_semaphores(&sigs)],
            ffi::Fence::null(),
        )?;
        let (scs, idxs) = ([sc.swapchain], [idx]);
        gpu.swap_fn.queue_present(gpu.queue, &ffi::PresentInfoKHR::default().wait_semaphores(&sigs).swapchains(&scs).image_indices(&idxs))?;
        d.queue_wait_idle(gpu.queue)?;
    }
    while wl.state.outputs.get(&id).is_some_and(|o| !o.closed) {
        wl.queue.blocking_dispatch(&mut wl.state)?;
    }
    Ok(())
}

/// Print a package's index and every texture header (format check over a library).
fn inspect(path: &std::path::Path) -> R<()> {
    let p = pkg::Pkg::open(path)?;
    println!("{} {} files", p.version, p.entries.len());
    for e in &p.entries {
        if e.name.ends_with(".tex") {
            match tex::parse(&p.read(&e.name)?) {
                Ok(t) => println!(
                    "{} {:?} fif={} flags={:#x} {}x{} (mem {}x{}) images={} mips={} frames={}",
                    e.name,
                    t.format,
                    t.fif,
                    t.flags,
                    t.width,
                    t.height,
                    t.tex_width,
                    t.tex_height,
                    t.images.len(),
                    t.images.first().map_or(0, Vec::len),
                    t.frames.len()
                ),
                Err(err) => println!("{} ERROR {err}", e.name),
            }
        } else {
            println!("{} {}", e.name, e.len);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn cli_builds_toggle_and_next_commands() {
        assert_eq!(toggle_cmd("pause", &s(&["pause"])), Ok("pause toggle".into()));
        assert_eq!(toggle_cmd("pause", &s(&["pause", "on", "--output", "DP-1"])), Ok("pause on DP-1".into()));
        assert_eq!(toggle_cmd("mute", &s(&["mute", "--output", "eDP-1", "--json"])), Ok("mute toggle eDP-1".into()));
        assert_eq!(toggle_cmd("mute", &s(&["mute", "off"])), Ok("mute off".into()));
        assert!(toggle_cmd("pause", &s(&["pause", "--output"])).is_err());
        assert!(toggle_cmd("mute", &s(&["mute", "loud"])).is_err());
        assert!(toggle_cmd("pause", &s(&["pause", "on", "extra"])).is_err());
    }

    #[test]
    fn cli_builds_recording_command_without_output() {
        assert_eq!(recording_cmd(&s(&["recording"])), Ok("recording toggle".into()));
        assert_eq!(recording_cmd(&s(&["recording", "toggle"])), Ok("recording toggle".into()));
        assert_eq!(recording_cmd(&s(&["recording", "on", "--json"])), Ok("recording on".into()));
        assert_eq!(recording_cmd(&s(&["recording", "--json", "off"])), Ok("recording off".into()));
        let global = "recording applies to every screen and takes no --output";
        assert_eq!(recording_cmd(&s(&["recording", "--output", "DP-1"])), Err(global.into()));
        assert_eq!(recording_cmd(&s(&["recording", "on", "--output"])), Err(global.into()));
        assert!(recording_cmd(&s(&["recording", "loud"])).is_err());
        assert!(recording_cmd(&s(&["recording", "on", "DP-1"])).is_err());
        assert!(recording_cmd(&s(&["recording", "on", "--output=DP-1"])).is_err());
    }

    #[test]
    fn parse_window_size_validates_format_and_bounds() {
        assert_eq!(parse_window_size("1280x720"), Ok((1280, 720)));
        assert_eq!(parse_window_size("800X600"), Ok((800, 600)));
        assert_eq!(parse_window_size("64x64"), Ok((64, 64)));
        assert_eq!(parse_window_size("8192x8192"), Ok((8192, 8192)));
        assert!(parse_window_size("63x720").is_err());
        assert!(parse_window_size("1280x63").is_err());
        assert!(parse_window_size("8193x720").is_err());
        assert!(parse_window_size("1280x8193").is_err());
        assert!(parse_window_size("0x720").is_err());
        assert!(parse_window_size("-100x720").is_err());
        assert!(parse_window_size("1280").is_err());
        assert!(parse_window_size("1280x720x1").is_err());
        assert!(parse_window_size("1280x").is_err());
        assert!(parse_window_size("abcxdef").is_err());
    }

    #[test]
    fn parse_run_opts_handles_window_and_size_flags() {
        assert_eq!(
            parse_run_opts(&s(&["run", "123"])),
            Ok(RunOpts { window: false, size: wl::DEFAULT_WINDOW_SIZE })
        );
        assert_eq!(
            parse_run_opts(&s(&["run", "123", "--window"])),
            Ok(RunOpts { window: true, size: wl::DEFAULT_WINDOW_SIZE })
        );
        assert_eq!(
            parse_run_opts(&s(&["run", "123", "--window", "--size", "1920x1080"])),
            Ok(RunOpts { window: true, size: (1920, 1080) })
        );
        assert_eq!(
            parse_run_opts(&s(&["run", "123", "--size", "800x600", "--window", "--fps", "60"])),
            Ok(RunOpts { window: true, size: (800, 600) })
        );
        assert_eq!(
            parse_run_opts(&s(&["run", "123", "--output", "--window"])),
            Ok(RunOpts { window: false, size: wl::DEFAULT_WINDOW_SIZE })
        );
        assert!(parse_run_opts(&s(&["run", "123", "--size", "800x600"])).is_err());
        assert!(parse_run_opts(&s(&["run", "123", "--window", "--size"])).is_err());
        assert!(parse_run_opts(&s(&["run", "123", "--window", "--size", "32x32"])).is_err());
        assert!(parse_run_opts(&s(&["run", "123", "--window", "--size", "--fps"])).is_err());
    }

    #[test]
    fn daemon_rejects_window_and_size_flags() {
        assert!(reject_daemon_window_flags(&s(&["daemon"])).is_ok());
        assert!(reject_daemon_window_flags(&s(&["daemon", "--output", "DP-1", "--layer", "above"])).is_ok());
        assert!(reject_daemon_window_flags(&s(&["daemon", "--output", "--window"])).is_ok());
        assert!(reject_daemon_window_flags(&s(&["daemon", "--window"])).is_err());
        assert!(reject_daemon_window_flags(&s(&["daemon", "--size", "1280x720"])).is_err());
    }

    #[test]
    fn resolve_web_html_checks_project_file() {
        use crate::web::resolve_web_html;
        let dir = std::env::temp_dir().join(format!("rust_lwpe_web_html_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type":"web","file":"index.html"}"#).unwrap();
        assert!(resolve_web_html(&dir).is_err());
        std::fs::write(dir.join("index.html"), "<!doctype html>").unwrap();
        assert_eq!(resolve_web_html(&dir).unwrap(), dir.canonicalize().unwrap().join("index.html"));
        // Reject traversal, absolute paths, and symlinks escaping the wallpaper directory.
        let outside = std::env::temp_dir().join(format!("rust_lwpe_web_outside_{}.html", std::process::id()));
        std::fs::write(&outside, "<!doctype html>").unwrap();
        std::fs::write(dir.join("project.json"), serde_json::json!({"type": "web", "file": outside}).to_string()).unwrap();
        assert!(resolve_web_html(&dir).is_err());
        std::fs::write(dir.join("project.json"), r#"{"type":"web","file":"../outside.html"}"#).unwrap();
        assert!(resolve_web_html(&dir).is_err());
        #[cfg(unix)]
        {
            let link = dir.join("escape.html");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            std::fs::write(dir.join("project.json"), r#"{"type":"web","file":"escape.html"}"#).unwrap();
            assert!(resolve_web_html(&dir).is_err());
        }
        let _ = std::fs::remove_file(&outside);
        std::fs::write(dir.join("project.json"), r#"{"type":"web","file":""}"#).unwrap();
        assert!(resolve_web_html(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_temp_props_skips_empty_and_cleans_up_on_drop() {
        let mut overrides = std::collections::HashMap::new();
        assert!(write_temp_props("42", &overrides).unwrap().is_none());
        overrides.insert("accent".to_string(), serde_json::json!("blue"));
        overrides.insert("_volume".to_string(), serde_json::json!(75));
        let path = {
            let tmp = write_temp_props("../my/web item", &overrides).unwrap().unwrap();
            let p = tmp.0.clone();
            assert!(p.is_file());
            let name = p.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("rust-lwpe-web-props-___my_web_item-"));
            let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
            assert_eq!(written, serde_json::json!({"accent": "blue", "_volume": 75}));
            p
        };
        assert!(!path.exists());
    }

    #[test]
    fn cli_builds_and_validates_profile_command() {
        assert_eq!(profile_cmd(&s(&["profile", "Work"])), Ok("profile Work".into()));
        assert_eq!(profile_cmd(&s(&["profile", "Dual monitors", "--json"])), Ok("profile Dual monitors".into()));
        assert_eq!(profile_cmd(&s(&["profile", "--json", "Work"])), Ok("profile Work".into()));
        assert_eq!(profile_cmd(&s(&["profile", "--", "--json"])), Ok("profile --json".into()));
        assert!(profile_cmd(&s(&["profile"])).is_err());
        assert!(profile_cmd(&s(&["profile", "Work", "extra"])).is_err());
        assert!(profile_cmd(&s(&["profile", "../evil"])).is_err());
        assert!(profile_cmd(&s(&["profile", ".hidden"])).is_err());
        assert!(profile_cmd(&s(&["profile", "Work\nquit"])).is_err());
        assert!(profile_cmd(&s(&["profile", " Work "])).is_err());
        assert!(profile_cmd(&s(&["profile", ""])).is_err());
    }

    #[test]
    fn cli_builds_flip_copy_and_swap_commands() {
        assert_eq!(flip_cmd(&s(&["flip", "--output", "DP-1"])), Ok("flip toggle DP-1".into()));
        assert_eq!(flip_cmd(&s(&["flip", "on", "--output", "DP-1", "--json"])), Ok("flip on DP-1".into()));
        assert_eq!(flip_cmd(&s(&["flip", "off", "--output", "DP-2"])), Ok("flip off DP-2".into()));
        assert!(flip_cmd(&s(&["flip"])).is_err());
        assert!(flip_cmd(&s(&["flip", "on"])).is_err());
        assert!(flip_cmd(&s(&["flip", "--output"])).is_err());

        assert_eq!(pair_cmd("copy", &s(&["copy", "eDP-1", "DP-1"])), Ok("copy eDP-1 DP-1".into()));
        assert_eq!(pair_cmd("swap", &s(&["swap", "DP-1", "HDMI-A-1", "--json"])), Ok("swap DP-1 HDMI-A-1".into()));
        assert!(pair_cmd("copy", &s(&["copy", "eDP-1"])).is_err());
        assert!(pair_cmd("copy", &s(&["copy", "eDP-1", "eDP-1"])).is_err());
        assert!(pair_cmd("swap", &s(&["swap", "a", "b", "c"])).is_err());
        assert!(pair_cmd("copy", &s(&["copy", "a b", "c"])).is_err());
    }

    #[test]
    fn cli_builds_and_validates_split_command() {
        assert_eq!(split_cmd(&s(&["split", "2x1", "--output", "DP-1"])), Ok("split 2x1 DP-1".into()));
        assert_eq!(split_cmd(&s(&["split", "3×2", "--output", "HDMI-A-1", "--json"])), Ok("split 3x2 HDMI-A-1".into()));
        assert_eq!(split_cmd(&s(&["split", "off", "--output", "DP-1"])), Ok("split off DP-1".into()));
        assert_eq!(split_cmd(&s(&["split", "1x1", "--output", "DP-1"])), Ok("split off DP-1".into()));
        assert_eq!(split_cmd(&s(&["split", "DP-1", "2x1"])), Ok("split 2x1 DP-1".into()));
        assert_eq!(split_cmd(&s(&["split", "DP-1", "v", "30%"])), Ok("split v 0.3 DP-1".into()));
        assert_eq!(split_cmd(&s(&["split", "DP-1#1", "horizontal", "0.65", "--json"])), Ok("split h 0.65 DP-1#1".into()));
        assert_eq!(split_cmd(&s(&["split", "move", "0.4", "--output", "DP-1/L"])), Ok("split move 0.4 DP-1/L".into()));
        assert_eq!(split_cmd(&s(&["split", "DP-1#2", "remove"])), Ok("split remove DP-1#2".into()));
        for bad in [&["split", "DP-1"][..], &["split", "DP-1", "v"], &["split", "DP-1", "v", "0.01"], &["split", "DP-1", "v", "nan"], &["split", "v", "30%"], &["split", "DP-1#0", "remove"], &["split", "DP 1", "remove"]] {
            assert!(split_cmd(&s(bad)).is_err(), "{bad:?}");
        }
        assert!(split_cmd(&s(&["split"])).is_err());
        assert!(split_cmd(&s(&["split", "2x1"])).is_err());
        assert!(split_cmd(&s(&["split", "2x1", "--output"])).is_err());
        assert!(split_cmd(&s(&["split", "5x1", "--output", "DP-1"])).is_err());
        assert!(split_cmd(&s(&["split", "0x2", "--output", "DP-1"])).is_err());
        assert!(split_cmd(&s(&["split", "2x1", "--output", "DP-1", "extra"])).is_err());
    }
}

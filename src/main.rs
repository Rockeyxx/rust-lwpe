mod audio;
mod ctl;
mod engine;
mod mdl;
mod media;
mod particles;
mod pkg;
mod playlist;
mod render;
mod scene;
mod screens;
mod script;
mod shader;
mod sound;
mod tex;
mod text;
mod timeline;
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
  stop [--output NAME]          tell the daemon to show nothing (on one screen)
  status [--json]               what the daemon is playing, its memory
  quit                          stop the daemon
  autostart [on|off]            start the daemon at login (no argument: show on/off)
  daemon [--output NAME] [--fps N] [--layer background|bottom|above]   run the background service
  run <id|folder> [--output NAME] [--fps N] [--layer background|bottom|above]   play in the foreground (testing)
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
        (Some("stop"), _) => ctl::send(format!("stop {}", opt(&args, "--output").unwrap_or_default()).trim_end(), json),
        (Some(c @ ("status" | "quit")), _) => ctl::send(c, json),
        (Some("daemon"), _) => ctl::daemon(output.as_deref(), fps, layer, &settings),
        (Some("run"), Some(id)) => run(id, output.as_deref(), fps, layer, &settings),
        (Some("autostart"), a) => ctl::autostart(a),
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

fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn run(id: &str, output: Option<&str>, fps: f32, layer: wl::LayerLevel, sound: &ctl::Settings) -> R<()> {
    let dir = ctl::resolve(id)?;
    let mut eng = engine::Engine::new(output, layer, &sound.displays, sound.playback_each)?;
    eng.set_fps(fps);
    eng.set_sound(sound.muted, sound.rules);
    eng.post_processing = sound.post_processing;
    eng.load(None, &dir, ctl::assets().as_deref())?;
    loop {
        std::thread::sleep(eng.tick(fps)?);
    }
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

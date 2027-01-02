//! Vulkan core: instance, integrated-GPU device, swapchain on a Wayland surface,
//! and GPU-only texture upload (staging copy freed right after).

use ash::{ext, khr, vk};
use serde_json::Value;
use std::error::Error;

pub type R<T> = Result<T, Box<dyn Error>>;

/// Wallpaper Engine's Anti-aliasing setting (`msaa` in `config.json`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Msaa {
    #[default]
    None,
    X2,
    X4,
    X8,
}

impl Msaa {
    pub fn parse(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("x2") => Self::X2,
            Some("x4") => Self::X4,
            Some("x8") => Self::X8,
            _ => Self::None,
        }
    }

    pub fn count(self) -> u32 {
        match self {
            Self::None => 1,
            Self::X2 => 2,
            Self::X4 => 4,
            Self::X8 => 8,
        }
    }

    /// Clamps the requested sample count down to the largest supported bit in `supported`
    /// (`limits.framebuffer_color_sample_counts & limits.framebuffer_depth_sample_counts`).
    pub fn resolve_samples(self, supported: vk::SampleCountFlags) -> vk::SampleCountFlags {
        clamp_sample_count(self.count(), supported)
    }
}

/// Clamps `requested` down to the largest matching supported sample-count flag, falling back to `TYPE_1`.
pub fn clamp_sample_count(requested: u32, supported: vk::SampleCountFlags) -> vk::SampleCountFlags {
    for (n, flag) in [
        (8, vk::SampleCountFlags::TYPE_8),
        (4, vk::SampleCountFlags::TYPE_4),
        (2, vk::SampleCountFlags::TYPE_2),
    ] {
        if requested >= n && supported.contains(flag) {
            return flag;
        }
    }
    vk::SampleCountFlags::TYPE_1
}

/// Current device-local VRAM usage and budget reported by Vulkan or DRM sysfs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VramUsage {
    pub used_bytes: u64,
    pub budget_bytes: u64,
}

const MAX_SYSFS_BYTES: usize = 64;

/// Sums usage and budget across `DEVICE_LOCAL` Vulkan memory heaps with non-zero budgets.
/// Returns `None` if no usable device-local heap budget is reported.
pub fn summarize_vk_memory_budget(
    mem: &vk::PhysicalDeviceMemoryProperties,
    budget: &vk::PhysicalDeviceMemoryBudgetPropertiesEXT<'_>,
) -> Option<VramUsage> {
    let count = (mem.memory_heap_count as usize).min(vk::MAX_MEMORY_HEAPS);
    let mut used_bytes = 0u64;
    let mut budget_bytes = 0u64;
    for i in 0..count {
        if !mem.memory_heaps[i].flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL) {
            continue;
        }
        let b = budget.heap_budget[i];
        if b == 0 {
            continue;
        }
        used_bytes = used_bytes.saturating_add(budget.heap_usage[i]);
        budget_bytes = budget_bytes.saturating_add(b);
    }
    (budget_bytes > 0).then_some(VramUsage { used_bytes, budget_bytes })
}

fn read_sysfs_bounded(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(MAX_SYSFS_BYTES);
    let n = f.take((MAX_SYSFS_BYTES + 1) as u64).read_to_end(&mut buf).ok()?;
    if n > MAX_SYSFS_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn read_sysfs_u64(path: &std::path::Path) -> Option<u64> {
    read_sysfs_bounded(path)?.trim().parse::<u64>().ok()
}

fn read_sysfs_hex(path: &std::path::Path) -> Option<u32> {
    let s = read_sysfs_bounded(path)?;
    let s = s.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u32::from_str_radix(hex, 16).ok()
}

fn is_drm_card_name(name: &str) -> bool {
    name.strip_prefix("card").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Reads VRAM usage from Linux DRM sysfs (`<drm>/card*/device/mem_info_vram_{used,total}`).
/// When `match_ids` is `Some((vendor_id, device_id))`, only a unique card whose sysfs `vendor`
/// and `device` hex IDs match is accepted, avoiding false readings from another or duplicate GPU.
pub fn read_sysfs_vram(drm: &std::path::Path, match_ids: Option<(u32, u32)>) -> Option<VramUsage> {
    let mut cards: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(drm)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            is_drm_card_name(&name).then(|| (name, e.path().join("device")))
        })
        .collect();
    cards.sort_by(|a, b| a.0.cmp(&b.0));
    let mut found: Option<VramUsage> = None;
    for (_, dev) in cards {
        if let Some((want_vid, want_did)) = match_ids {
            let (Some(vid), Some(did)) = (read_sysfs_hex(&dev.join("vendor")), read_sysfs_hex(&dev.join("device"))) else {
                continue;
            };
            if vid != want_vid || did != want_did {
                continue;
            }
        }
        let (Some(used_bytes), Some(budget_bytes)) = (
            read_sysfs_u64(&dev.join("mem_info_vram_used")),
            read_sysfs_u64(&dev.join("mem_info_vram_total")),
        ) else {
            continue;
        };
        if budget_bytes > 0 {
            if match_ids.is_none() {
                return Some(VramUsage { used_bytes, budget_bytes });
            }
            if found.is_some() {
                return None;
            }
            found = Some(VramUsage { used_bytes, budget_bytes });
        }
    }
    found
}

pub struct Gpu {
    _entry: ash::Entry,
    _instance: ash::Instance,
    pub pdev: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub mem: vk::PhysicalDeviceMemoryProperties,
    pub pool: vk::CommandPool,
    pub surface_fn: khr::surface::Instance,
    pub swap_fn: khr::swapchain::Device,
    hdr_metadata_fn: Option<ext::hdr_metadata::Device>,
    wl_fn: khr::wayland_surface::Instance,
    pub name: String,
    pub ubo_align: u64,
    pub max_aniso: f32,
    /// Swapchain images can be sampled, so bloom reads the scene from the screen image without a full-size copy.
    pub swap_sampled: bool,
    /// Sample counts supported by both framebuffer color and depth attachments.
    pub msaa_sample_counts: vk::SampleCountFlags,
    /// Sample counts supported for sampling multisampled depth and color images (`sampler2DMS` depth/normal resolve).
    pub sampled_msaa_counts: vk::SampleCountFlags,
    /// Whether `VK_EXT_memory_budget` was advertised and enabled on this device.
    pub memory_budget: bool,
    pub has_swapchain_colorspace: bool,
    vendor_id: u32,
    device_id: u32,
}

impl Gpu {
    /// Picks the integrated GPU unless `RUST_LWPE_GPU=discrete`.
    pub fn new(display: *mut std::ffi::c_void, wl_surface: *mut std::ffi::c_void) -> R<(Self, vk::SurfaceKHR)> {
        limit_loader();
        let entry = unsafe { ash::Entry::load()? };
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let mut exts = vec![khr::surface::NAME.as_ptr(), khr::wayland_surface::NAME.as_ptr()];
        let has_swapchain_colorspace = unsafe { entry.enumerate_instance_extension_properties(None) }
            .is_ok_and(|xs| xs.iter().any(|x| x.extension_name_as_c_str().ok() == Some(vk::EXT_SWAPCHAIN_COLORSPACE_NAME)));
        if has_swapchain_colorspace { exts.push(vk::EXT_SWAPCHAIN_COLORSPACE_NAME.as_ptr()); }
        let instance = unsafe {
            entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&exts), None)?
        };
        let surface_fn = khr::surface::Instance::new(&entry, &instance);
        let wl_fn = khr::wayland_surface::Instance::new(&entry, &instance);
        let surface = unsafe { wl_fn.create_wayland_surface(&vk::WaylandSurfaceCreateInfoKHR::default().display(display as _).surface(wl_surface as _), None)? };
        let want = if std::env::var("RUST_LWPE_GPU").as_deref() == Ok("discrete") {
            vk::PhysicalDeviceType::DISCRETE_GPU
        } else {
            vk::PhysicalDeviceType::INTEGRATED_GPU
        };
        let mut best: Option<(u8, vk::PhysicalDevice, u32, String, u64, f32, vk::SampleCountFlags, vk::SampleCountFlags, u32, u32)> = None;
        for pdev in unsafe { instance.enumerate_physical_devices()? } {
            let props = unsafe { instance.get_physical_device_properties(pdev) };
            if props.api_version < vk::API_VERSION_1_3 {
                continue;
            }
            let qfs = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            let Some(qfi) = (0..qfs.len() as u32).find(|&i| {
                qfs[i as usize].queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && unsafe { surface_fn.get_physical_device_surface_support(pdev, i, surface).unwrap_or(false) }
            }) else {
                continue;
            };
            let score = (props.device_type == want) as u8;
            if best.as_ref().is_none_or(|(s, ..)| score > *s) {
                let name = props.device_name_as_c_str().unwrap_or_default().to_string_lossy().into_owned();
                let ubo_align = props.limits.min_uniform_buffer_offset_alignment.max(16);
                let aniso = unsafe { instance.get_physical_device_features(pdev) }.sampler_anisotropy == vk::TRUE;
                let msaa_sample_counts = props.limits.framebuffer_color_sample_counts & props.limits.framebuffer_depth_sample_counts;
                let sampled_msaa_counts = props.limits.sampled_image_depth_sample_counts & props.limits.sampled_image_color_sample_counts;
                best = Some((score, pdev, qfi, name, ubo_align, if aniso { props.limits.max_sampler_anisotropy.min(16.0) } else { 1.0 }, msaa_sample_counts, sampled_msaa_counts, props.vendor_id, props.device_id));
            }
        }
        let (_, pdev, qfi, name, ubo_align, max_aniso, msaa_sample_counts, sampled_msaa_counts, vendor_id, device_id) = best.ok_or("no Vulkan 1.3 GPU can present to this Wayland surface")?;
        let prio = [1.0];
        let qinfo = [vk::DeviceQueueCreateInfo::default().queue_family_index(qfi).queue_priorities(&prio)];
        let dev_exts = unsafe { instance.enumerate_device_extension_properties(pdev) }.unwrap_or_default();
        let has_dev_ext = |name: &std::ffi::CStr| {
            dev_exts.iter().any(|e| e.extension_name_as_c_str().ok() == Some(name))
        };
        let memory_budget = has_dev_ext(vk::EXT_MEMORY_BUDGET_NAME);
        let has_hdr_metadata = has_dev_ext(ext::hdr_metadata::NAME);
        let mut dexts = vec![khr::swapchain::NAME.as_ptr()];
        if memory_budget {
            dexts.push(vk::EXT_MEMORY_BUDGET_NAME.as_ptr());
        }
        if has_hdr_metadata {
            dexts.push(ext::hdr_metadata::NAME.as_ptr());
        }
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true).synchronization2(true);
        let device = unsafe {
            instance.create_device(
                pdev,
                &vk::DeviceCreateInfo::default().queue_create_infos(&qinfo).enabled_extension_names(&dexts).enabled_features(&vk::PhysicalDeviceFeatures::default().sampler_anisotropy(max_aniso > 1.0)).push_next(&mut f13),
                None,
            )?
        };
        let queue = unsafe { device.get_device_queue(qfi, 0) };
        let mem = unsafe { instance.get_physical_device_memory_properties(pdev) };
        let pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(qfi).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?
        };
        let swap_fn = khr::swapchain::Device::new(&instance, &device);
        let hdr_metadata_fn = has_hdr_metadata.then(|| ext::hdr_metadata::Device::new(&instance, &device));
        let swap_sampled = unsafe { surface_fn.get_physical_device_surface_capabilities(pdev, surface) }.is_ok_and(|c| c.supported_usage_flags.contains(vk::ImageUsageFlags::SAMPLED));
        Ok((Gpu { _entry: entry, _instance: instance, pdev, device, queue, mem, pool, surface_fn, swap_fn, hdr_metadata_fn, wl_fn, name, ubo_align, max_aniso, swap_sampled, msaa_sample_counts, sampled_msaa_counts, memory_budget, has_swapchain_colorspace, vendor_id, device_id }, surface))
    }

    /// Queries device-local VRAM usage and budget lazily without extra threads or subprocesses.
    /// Uses `VK_EXT_memory_budget` when enabled on this device, falling back to Linux DRM sysfs.
    pub fn vram_usage(&self) -> Option<VramUsage> {
        if self.memory_budget {
            let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
            let mem = {
                let mut props = vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
                // SAFETY: Vulkan 1.3 provides `get_physical_device_memory_properties2`, and
                // `VK_EXT_memory_budget` is enabled on this device when `self.memory_budget` is true.
                unsafe {
                    self._instance.get_physical_device_memory_properties2(self.pdev, &mut props);
                }
                props.memory_properties
            };
            if let Some(usage) = summarize_vk_memory_budget(&mem, &budget) {
                return Some(usage);
            }
        }
        read_sysfs_vram(std::path::Path::new("/sys/class/drm"), Some((self.vendor_id, self.device_id)))
    }

    pub fn msaa_samples(&self, msaa: Msaa) -> vk::SampleCountFlags {
        msaa.resolve_samples(self.msaa_sample_counts)
    }

    pub fn max_ubo_range(&self) -> u64 {
        unsafe { self._instance.get_physical_device_properties(self.pdev).limits.max_uniform_buffer_range as u64 }
    }

    pub fn max_image_side(&self) -> u32 {
        unsafe { self._instance.get_physical_device_properties(self.pdev).limits.max_image_dimension2_d }
    }

    pub fn surface(&self, display: *mut std::ffi::c_void, wl_surface: *mut std::ffi::c_void) -> R<vk::SurfaceKHR> {
        Ok(unsafe { self.wl_fn.create_wayland_surface(&vk::WaylandSurfaceCreateInfoKHR::default().display(display as _).surface(wl_surface as _), None)? })
    }

    pub fn destroy_surface(&self, surface: vk::SurfaceKHR) {
        unsafe { self.surface_fn.destroy_surface(surface, None) };
    }

    pub fn set_hdr_metadata(&self, swapchain: vk::SwapchainKHR, hdr_params: [f32; 2]) {
        if let Some(hdr_fn) = &self.hdr_metadata_fn
            && swapchain != vk::SwapchainKHR::null()
        {
            let meta = hdr_metadata_for_params(hdr_params);
            unsafe { hdr_fn.set_hdr_metadata(&[swapchain], &[meta]) };
        }
    }

    pub fn mem_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> R<u32> {
        (0..self.mem.memory_type_count)
            .find(|&i| bits & (1 << i) != 0 && self.mem.memory_types[i as usize].property_flags.contains(flags))
            .ok_or_else(|| format!("no memory type {flags:?}").into())
    }

    pub fn alloc(&self, req: vk::MemoryRequirements, flags: vk::MemoryPropertyFlags) -> R<vk::DeviceMemory> {
        let info = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(self.mem_type(req.memory_type_bits, flags)?);
        Ok(unsafe { self.device.allocate_memory(&info, None)? })
    }

    /// Host-visible buffer filled with `data`.
    pub fn buffer(&self, data: &[u8], usage: vk::BufferUsageFlags) -> R<(vk::Buffer, vk::DeviceMemory)> {
        self.buffer_with(data.len() as u64, usage, |dst| dst[..data.len()].copy_from_slice(data))
    }

    /// Host-visible buffer of `size` bytes, filled in place by `fill` (no extra CPU copy).
    pub fn buffer_with(&self, size: u64, usage: vk::BufferUsageFlags, fill: impl FnOnce(&mut [u8])) -> R<(vk::Buffer, vk::DeviceMemory)> {
        let d = &self.device;
        let size = size.max(4);
        unsafe {
            let buf = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)?;
            let mem = self.alloc(d.get_buffer_memory_requirements(buf), vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)?;
            d.bind_buffer_memory(buf, mem, 0)?;
            let p = d.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8;
            fill(std::slice::from_raw_parts_mut(p, size as usize));
            d.unmap_memory(mem);
            Ok((buf, mem))
        }
    }

    /// Run `f` on a one-shot command buffer and wait for it.
    pub fn one_shot(&self, f: impl FnOnce(vk::CommandBuffer)) -> R<()> {
        let d = &self.device;
        unsafe {
            let cb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.pool).command_buffer_count(1))?[0];
            d.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            f(cb);
            d.end_command_buffer(cb)?;
            let cbs = [cb];
            d.queue_submit(self.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null())?;
            d.queue_wait_idle(self.queue)?;
            d.free_command_buffers(self.pool, &cbs);
        }
        Ok(())
    }
}

/// Keep the Vulkan loader from loading drivers and layers a wallpaper never uses: only the
/// boot GPU's Mesa driver (the integrated GPU on laptops), no implicit layers (overlays such as
/// MangoHud). Measured on the floor spike: 82.6 MB -> 31.3 MB RSS. User-set variables win.
fn limit_loader() {
    let discrete = std::env::var("RUST_LWPE_GPU").as_deref() == Ok("discrete");
    let set = |k: &str, v: &str| {
        if std::env::var_os(k).is_none() {
            // Safety: called before the loader or any other thread starts.
            unsafe { std::env::set_var(k, v) };
        }
    };
    set("VK_LOADER_LAYERS_DISABLE", "~implicit~");
    if discrete {
        return;
    }
    let boot = std::fs::read_dir("/sys/class/drm").into_iter().flatten().flatten().find_map(|e| {
        let dev = e.path().join("device");
        (std::fs::read_to_string(dev.join("boot_vga")).ok()?.trim() == "1").then(|| std::fs::read_to_string(dev.join("vendor")).ok())?
    });
    match boot.as_deref().map(str::trim) {
        Some("0x1002") => set("VK_LOADER_DRIVERS_SELECT", "*radeon*"),
        Some("0x8086") => set("VK_LOADER_DRIVERS_SELECT", "*intel*"),
        _ => {}
    }
}

pub fn barrier(
    d: &ash::Device,
    cb: vk::CommandBuffer,
    img: vk::Image,
    from: vk::ImageLayout,
    to: vk::ImageLayout,
    mips: u32,
) {
    let b = [vk::ImageMemoryBarrier2::default()
        .image(img)
        .old_layout(from)
        .new_layout(to)
        .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
        .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
        .subresource_range(color_range(mips))];
    unsafe { d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().image_memory_barriers(&b)) };
}

/// Moves a depth attachment into DEPTH_ATTACHMENT_OPTIMAL after earlier depth writes finish.
pub fn depth_barrier(d: &ash::Device, cb: vk::CommandBuffer, img: vk::Image, from: vk::ImageLayout) {
    let tests = vk::PipelineStageFlags2::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags2::LATE_FRAGMENT_TESTS;
    let b = [vk::ImageMemoryBarrier2::default()
        .image(img)
        .old_layout(from)
        .new_layout(vk::ImageLayout::DEPTH_ATTACHMENT_OPTIMAL)
        .src_stage_mask(tests)
        .dst_stage_mask(tests)
        .src_access_mask(vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_READ | vk::AccessFlags2::DEPTH_STENCIL_ATTACHMENT_WRITE)
        .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::DEPTH).level_count(1).layer_count(1))];
    unsafe { d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().image_memory_barriers(&b)) };
}

/// Moves a depth image between layouts, waiting for all earlier work (once per frame for the shadow atlas).
pub fn depth_layout(d: &ash::Device, cb: vk::CommandBuffer, img: vk::Image, from: vk::ImageLayout, to: vk::ImageLayout) {
    let b = [vk::ImageMemoryBarrier2::default()
        .image(img)
        .old_layout(from)
        .new_layout(to)
        .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
        .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)
        .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::DEPTH).level_count(1).layer_count(1))];
    unsafe { d.cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().image_memory_barriers(&b)) };
}

pub fn color_range(mips: u32) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(mips).layer_count(1)
}

/// A sampled image living only in DEVICE_LOCAL memory.
pub struct Texture {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub rt_view: vk::ImageView,
    pub levels: u32,
    pub mem: vk::DeviceMemory,
    pub width: u32,
    pub height: u32,
}

impl Texture {
    /// Upload mip levels (`mips[i]` = tightly packed bytes of level i, largest first).
    /// The staging buffer is freed before returning; the caller drops its CPU bytes.
    pub fn upload(gpu: &Gpu, format: vk::Format, width: u32, height: u32, mips: &[&[u8]]) -> R<Self> {
        let d = &gpu.device;
        let mut offsets = vec![];
        let mut total = 0u64;
        for m in mips {
            offsets.push(total);
            total = (total + m.len() as u64).next_multiple_of(16); // BC block alignment
        }
        let (sbuf, smem) = gpu.buffer_with(total, vk::BufferUsageFlags::TRANSFER_SRC, |dst| {
            for (m, &o) in mips.iter().zip(&offsets) {
                dst[o as usize..o as usize + m.len()].copy_from_slice(m);
            }
        })?;
        let levels = mips.len() as u32;
        unsafe {
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width, height, depth: 1 })
                    .mip_levels(levels)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST),
                None,
            )?;
            let mem = gpu.alloc(d.get_image_memory_requirements(image), vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            d.bind_image_memory(image, mem, 0)?;
            gpu.one_shot(|cb| {
                barrier(d, cb, image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, levels);
                let regions: Vec<_> = (0..levels)
                    .map(|i| {
                        vk::BufferImageCopy::default()
                            .buffer_offset(offsets[i as usize])
                            .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).mip_level(i).layer_count(1))
                            .image_extent(vk::Extent3D { width: (width >> i).max(1), height: (height >> i).max(1), depth: 1 })
                    })
                    .collect();
                d.cmd_copy_buffer_to_image(cb, sbuf, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions);
                barrier(d, cb, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, levels);
            })?;
            d.destroy_buffer(sbuf, None);
            d.free_memory(smem, None);
            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D).format(format).subresource_range(color_range(levels)),
                None,
            )?;
            Ok(Texture { image, view, rt_view: view, levels, mem, width, height })
        }
    }

    /// A D32 depth attachment, left UNDEFINED: each frame clears it after `depth_barrier`. `sampled` for shadow maps.
    pub fn depth(gpu: &Gpu, width: u32, height: u32, sampled: bool) -> R<Self> {
        Self::depth_msaa(gpu, width, height, sampled, vk::SampleCountFlags::TYPE_1)
    }

    /// A D32 depth attachment with the given sample count. Sets `SAMPLED` when requested and supported by the device.
    pub fn depth_msaa(gpu: &Gpu, width: u32, height: u32, sampled: bool, samples: vk::SampleCountFlags) -> R<Self> {
        let d = &gpu.device;
        let (width, height, format) = (width.max(1), height.max(1), vk::Format::D32_SFLOAT);
        let sampled = sampled && (samples == vk::SampleCountFlags::TYPE_1 || gpu.sampled_msaa_counts.contains(samples));
        unsafe {
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width, height, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(samples)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | if sampled { vk::ImageUsageFlags::SAMPLED } else { vk::ImageUsageFlags::empty() }),
                None,
            )?;
            let mem = gpu.alloc(d.get_image_memory_requirements(image), vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            d.bind_image_memory(image, mem, 0)?;
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::DEPTH).level_count(1).layer_count(1);
            let view = d.create_image_view(&vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D).format(format).subresource_range(range), None)?;
            Ok(Texture { image, view, rt_view: view, levels: 1, mem, width, height })
        }
    }

    /// Multisampled color render target in `UNDEFINED` layout (for scene MSAA, resolved with `resolve_image`).
    pub fn target_msaa(gpu: &Gpu, format: vk::Format, width: u32, height: u32, samples: vk::SampleCountFlags) -> R<Self> {
        Self::target_msaa_usage(gpu, format, width, height, samples, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
    }

    /// Multisampled sampled color render target in `UNDEFINED` layout (for Ultra `_rt_SSAONormals` sample-0 resolve).
    pub fn target_msaa_sampled(gpu: &Gpu, format: vk::Format, width: u32, height: u32, samples: vk::SampleCountFlags) -> R<Self> {
        Self::target_msaa_usage(gpu, format, width, height, samples, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED)
    }

    fn target_msaa_usage(
        gpu: &Gpu,
        format: vk::Format,
        width: u32,
        height: u32,
        samples: vk::SampleCountFlags,
        usage: vk::ImageUsageFlags,
    ) -> R<Self> {
        let d = &gpu.device;
        let (width, height) = (width.max(1), height.max(1));
        unsafe {
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width, height, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(samples)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(usage)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let mem = gpu.alloc(d.get_image_memory_requirements(image), vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            d.bind_image_memory(image, mem, 0)?;
            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D).format(format).subresource_range(color_range(1)),
                None,
            )?;
            Ok(Texture { image, view, rt_view: view, levels: 1, mem, width, height })
        }
    }

    /// Offscreen render target in `SHADER_READ_ONLY_OPTIMAL` (supports color attachment + sampling + copy).
    pub fn target(gpu: &Gpu, format: vk::Format, width: u32, height: u32, levels: u32) -> R<Self> {
        let d = &gpu.device;
        let (width, height) = (width.max(1), height.max(1));
        unsafe {
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width, height, depth: 1 })
                    .mip_levels(levels)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(
                        vk::ImageUsageFlags::COLOR_ATTACHMENT
                            | vk::ImageUsageFlags::SAMPLED
                            | vk::ImageUsageFlags::TRANSFER_SRC
                            | vk::ImageUsageFlags::TRANSFER_DST,
                    )
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let req = d.get_image_memory_requirements(image);
            let mem = gpu.alloc(req, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            d.bind_image_memory(image, mem, 0)?;
            gpu.one_shot(|cb| barrier(d, cb, image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, levels))?;
            let make_view = |n| d.create_image_view(&vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D).format(format).subresource_range(color_range(n)), None);
            let view = make_view(levels)?;
            let rt_view = if levels > 1 { make_view(1)? } else { view };
            Ok(Texture { image, view, rt_view, levels, mem, width, height })
        }
    }
}

pub fn blit(d: &ash::Device, cb: vk::CommandBuffer, src: &Texture, dst: &Texture) {
    let ro = vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL;
    barrier(d, cb, src.image, ro, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
    barrier(d, cb, dst.image, ro, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
    let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let end = |t: &Texture| vk::Offset3D { x: t.width as i32, y: t.height as i32, z: 1 };
    let r = [vk::ImageBlit::default().src_subresource(sub).src_offsets([vk::Offset3D::default(), end(src)]).dst_subresource(sub).dst_offsets([vk::Offset3D::default(), end(dst)])];
    unsafe { d.cmd_blit_image(cb, src.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &r, vk::Filter::LINEAR) };
    barrier(d, cb, src.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ro, 1);
    barrier(d, cb, dst.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, ro, 1);
}

pub fn blit_dst_rect_offsets(dst: [u32; 4], flip: bool) -> [vk::Offset3D; 2] {
    let [x, y, w, h] = dst;
    let x0 = x as i32;
    let y0 = y as i32;
    let x1 = x.saturating_add(w) as i32;
    let y1 = y.saturating_add(h) as i32;
    if flip {
        [vk::Offset3D { x: x1, y: y0, z: 0 }, vk::Offset3D { x: x0, y: y1, z: 1 }]
    } else {
        [vk::Offset3D { x: x0, y: y0, z: 0 }, vk::Offset3D { x: x1, y: y1, z: 1 }]
    }
}

/// Blit `src_rect` from `src` (already in `TRANSFER_SRC_OPTIMAL`) into `dst_rect` of `dst`
/// (already in `TRANSFER_DST_OPTIMAL`). Caller owns the layout transitions on `dst`.
pub fn blit_region(d: &ash::Device, cb: vk::CommandBuffer, src: vk::Image, src_rect: [f32; 4], dst: vk::Image, dst_rect: [u32; 4], flip: bool) {
    let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let at = |x: f32, y: f32| vk::Offset3D { x: x.round() as i32, y: y.round() as i32, z: 0 };
    let mut src_end = at(src_rect[0] + src_rect[2], src_rect[1] + src_rect[3]);
    src_end.z = 1;
    let r = [vk::ImageBlit::default()
        .src_subresource(sub)
        .src_offsets([at(src_rect[0], src_rect[1]), src_end])
        .dst_subresource(sub)
        .dst_offsets(blit_dst_rect_offsets(dst_rect, flip))];
    unsafe { d.cmd_blit_image(cb, src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &r, vk::Filter::LINEAR) };
}

pub fn clear_dst_black(d: &ash::Device, cb: vk::CommandBuffer, dst: vk::Image) {
    let color = vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] };
    unsafe { d.cmd_clear_color_image(cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &color, &[color_range(1)]) };
}

pub fn clear_dst_transparent(d: &ash::Device, cb: vk::CommandBuffer, dst: vk::Image) {
    let color = vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 0.0] };
    unsafe { d.cmd_clear_color_image(cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &color, &[color_range(1)]) };
}

pub fn clear_dst_rect_black(d: &ash::Device, cb: vk::CommandBuffer, dst_view: vk::ImageView, dst: vk::Image, rect: [u32; 4]) {
    if rect[2] == 0 || rect[3] == 0 {
        return;
    }
    barrier(d, cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
    let att = [vk::RenderingAttachmentInfo::default()
        .image_view(dst_view)
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
    let info = vk::RenderingInfo::default()
        .render_area(vk::Rect2D {
            offset: vk::Offset2D { x: rect[0] as i32, y: rect[1] as i32 },
            extent: vk::Extent2D { width: rect[2], height: rect[3] },
        })
        .layer_count(1)
        .color_attachments(&att);
    unsafe {
        d.cmd_begin_rendering(cb, &info);
        d.cmd_end_rendering(cb);
    }
    barrier(d, cb, dst, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
}

pub fn copy_image(
    d: &ash::Device,
    cb: vk::CommandBuffer,
    src: vk::Image,
    src_layout: vk::ImageLayout,
    dst: vk::Image,
    dst_layout: vk::ImageLayout,
    from: vk::Rect2D,
) {
    barrier(d, cb, src, src_layout, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
    barrier(d, cb, dst, dst_layout, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
    let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let region = [vk::ImageCopy::default()
        .src_subresource(sub)
        .dst_subresource(sub)
        .src_offset(vk::Offset3D { x: from.offset.x, y: from.offset.y, z: 0 })
        .extent(vk::Extent3D { width: from.extent.width, height: from.extent.height, depth: 1 })];
    unsafe { d.cmd_copy_image(cb, src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &region) };
    barrier(d, cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, 1);
    barrier(d, cb, src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
}

/// Resolves a multisampled color attachment (`src`, in `COLOR_ATTACHMENT_OPTIMAL`) into a 1x color target (`dst`),
/// leaving both in `COLOR_ATTACHMENT_OPTIMAL`.
pub fn resolve_image(
    d: &ash::Device,
    cb: vk::CommandBuffer,
    src: vk::Image,
    dst: vk::Image,
    dst_layout: vk::ImageLayout,
    extent: vk::Extent2D,
) {
    barrier(d, cb, src, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, 1);
    barrier(d, cb, dst, dst_layout, vk::ImageLayout::TRANSFER_DST_OPTIMAL, 1);
    let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let region = [vk::ImageResolve::default()
        .src_subresource(sub)
        .dst_subresource(sub)
        .extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 })];
    unsafe {
        d.cmd_resolve_image(cb, src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &region);
    }
    barrier(d, cb, dst, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
    barrier(d, cb, src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, 1);
}

/// Builds `VkHdrMetadataEXT` for ITU-R BT.2020 HDR10 PQ output from `(sdr_white_scale, hdr_boost)`
/// so Wayland compositors (KWin, Hyprland) do not assume a 10,000-nit mastering peak and dim SDR white.
pub fn hdr_metadata_for_params(hdr_params: [f32; 2]) -> vk::HdrMetadataEXT<'static> {
    let peak = (hdr_params[0] + hdr_params[1]) * 80.0;
    let max_nits = if peak.is_nan() { 203.0 } else { peak.floor().clamp(203.0, 10000.0) };
    vk::HdrMetadataEXT::default()
        .display_primary_red(vk::XYColorEXT { x: 0.708, y: 0.292 })
        .display_primary_green(vk::XYColorEXT { x: 0.170, y: 0.797 })
        .display_primary_blue(vk::XYColorEXT { x: 0.131, y: 0.046 })
        .white_point(vk::XYColorEXT { x: 0.3127, y: 0.3290 })
        .max_luminance(max_nits)
        .min_luminance(0.0)
        .max_content_light_level(max_nits)
        .max_frame_average_light_level(203.0_f32.min(max_nits))
}

pub struct Swapchain {
    pub swapchain: vk::SwapchainKHR,
    pub images: Vec<vk::Image>,
    pub views: Vec<vk::ImageView>,
    pub format: vk::Format,
    pub extent: vk::Extent2D,
    pub transparent: bool,
    pub hdr: bool,
}

fn is_sdr_candidate(f: &vk::SurfaceFormatKHR) -> bool {
    f.format != vk::Format::R16G16B16A16_SFLOAT
        && f.color_space != vk::ColorSpaceKHR::HDR10_ST2084_EXT
        && f.color_space != vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT
}

fn choose_surface_format(
    formats: &[vk::SurfaceFormatKHR],
    has_colorspace: bool,
    want_transparent: bool,
    want_hdr: bool,
) -> Option<(vk::SurfaceFormatKHR, bool)> {
    if want_hdr && has_colorspace {
        let pq10 = vk::SurfaceFormatKHR { format: vk::Format::A2B10G10R10_UNORM_PACK32, color_space: vk::ColorSpaceKHR::HDR10_ST2084_EXT };
        let pq16 = vk::SurfaceFormatKHR { format: vk::Format::R16G16B16A16_SFLOAT, color_space: vk::ColorSpaceKHR::HDR10_ST2084_EXT };
        if !want_transparent {
            if formats.contains(&pq10) {
                return Some((pq10, true));
            }
            if formats.contains(&pq16) {
                return Some((pq16, true));
            }
        } else if formats.contains(&pq16) {
            return Some((pq16, true));
        }
    }
    let sdr_bgra = vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_UNORM, color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR };
    formats
        .iter()
        .find(|&&f| f == sdr_bgra)
        .or_else(|| formats.iter().find(|f| is_sdr_candidate(f) && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR))
        .or_else(|| formats.iter().find(|f| is_sdr_candidate(f) && f.format == vk::Format::B8G8R8A8_UNORM))
        .or_else(|| formats.iter().find(|f| is_sdr_candidate(f)))
        .or_else(|| formats.first())
        .copied()
        .map(|f| (f, false))
}

impl Swapchain {
    pub fn new(gpu: &Gpu, surface: vk::SurfaceKHR, width: u32, height: u32) -> R<Self> {
        Self::new_with_alpha(gpu, surface, width, height, false)
    }

    pub fn new_with_alpha(gpu: &Gpu, surface: vk::SurfaceKHR, width: u32, height: u32, want_transparent: bool) -> R<Self> {
        Self::new_with_options(gpu, surface, width, height, want_transparent, false, vk::SwapchainKHR::null())
    }

    pub fn new_with_options(
        gpu: &Gpu,
        surface: vk::SurfaceKHR,
        width: u32,
        height: u32,
        want_transparent: bool,
        want_hdr: bool,
        old_swapchain: vk::SwapchainKHR,
    ) -> R<Self> {
        let d = &gpu.device;
        unsafe {
            let caps = gpu.surface_fn.get_physical_device_surface_capabilities(gpu.pdev, surface)?;
            let formats = gpu.surface_fn.get_physical_device_surface_formats(gpu.pdev, surface)?;
            let transparent = want_transparent && caps.supported_composite_alpha.contains(vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED);
            let (format, selected_hdr) = choose_surface_format(&formats, gpu.has_swapchain_colorspace, transparent, want_hdr).ok_or("surface has no formats")?;
            let extent = if caps.current_extent.width != u32::MAX {
                caps.current_extent
            } else {
                vk::Extent2D { width, height }
            };
            // Two images: a wallpaper never needs triple buffering.
            let count = caps.min_image_count.max(2).min(if caps.max_image_count == 0 { u32::MAX } else { caps.max_image_count });
            let alpha = if transparent { vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED } else { vk::CompositeAlphaFlagsKHR::OPAQUE };
            let swapchain = gpu.swap_fn.create_swapchain(
                &vk::SwapchainCreateInfoKHR::default()
                    .surface(surface)
                    .min_image_count(count)
                    .image_format(format.format)
                    .image_color_space(format.color_space)
                    .image_extent(extent)
                    .image_array_layers(1)
                    .image_usage(
                        vk::ImageUsageFlags::COLOR_ATTACHMENT
                            | vk::ImageUsageFlags::TRANSFER_DST
                            | vk::ImageUsageFlags::TRANSFER_SRC
                            | if gpu.swap_sampled { vk::ImageUsageFlags::SAMPLED } else { vk::ImageUsageFlags::empty() },
                    )
                    .pre_transform(vk::SurfaceTransformFlagsKHR::IDENTITY)
                    .composite_alpha(alpha)
                    .present_mode(vk::PresentModeKHR::FIFO)
                    .clipped(true)
                    .old_swapchain(old_swapchain),
                None,
            )?;
            let images = match gpu.swap_fn.get_swapchain_images(swapchain) {
                Ok(imgs) => imgs,
                Err(e) => {
                    gpu.swap_fn.destroy_swapchain(swapchain, None);
                    return Err(e.into());
                }
            };
            let mut views = Vec::with_capacity(images.len());
            for &image in &images {
                match d.create_image_view(
                    &vk::ImageViewCreateInfo::default().image(image).view_type(vk::ImageViewType::TYPE_2D).format(format.format).subresource_range(color_range(1)),
                    None,
                ) {
                    Ok(v) => views.push(v),
                    Err(e) => {
                        for v in views {
                            d.destroy_image_view(v, None);
                        }
                        gpu.swap_fn.destroy_swapchain(swapchain, None);
                        return Err(e.into());
                    }
                }
            }
            Ok(Swapchain { swapchain, images, views, format: format.format, extent, transparent, hdr: selected_hdr })
        }
    }

    pub fn destroy(&mut self, gpu: &Gpu) {
        unsafe {
            for v in self.views.drain(..) {
                gpu.device.destroy_image_view(v, None);
            }
            self.images.clear();
            if self.swapchain != vk::SwapchainKHR::null() {
                gpu.swap_fn.destroy_swapchain(self.swapchain, None);
                self.swapchain = vk::SwapchainKHR::null();
            }
            self.hdr = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hdr_surface_format_prefers_pq10_opaque_and_fp16_transparent() {
        let sdr = vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_UNORM, color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR };
        let pq10 = vk::SurfaceFormatKHR { format: vk::Format::A2B10G10R10_UNORM_PACK32, color_space: vk::ColorSpaceKHR::HDR10_ST2084_EXT };
        let pq16 = vk::SurfaceFormatKHR { format: vk::Format::R16G16B16A16_SFLOAT, color_space: vk::ColorSpaceKHR::HDR10_ST2084_EXT };
        let scrgb = vk::SurfaceFormatKHR { format: vk::Format::R16G16B16A16_SFLOAT, color_space: vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT };

        // Opaque HDR prefers 10-bit PQ, falls back to FP16 PQ, and ignores EXTENDED_SRGB_LINEAR_EXT.
        assert_eq!(choose_surface_format(&[sdr, pq16, pq10], true, false, true), Some((pq10, true)));
        assert_eq!(choose_surface_format(&[sdr, pq16], true, false, true), Some((pq16, true)));
        assert_eq!(choose_surface_format(&[sdr, scrgb], true, false, true), Some((sdr, false)));
        assert_eq!(choose_surface_format(&[sdr, pq10, pq16], false, false, true), Some((sdr, false)));
        assert_eq!(choose_surface_format(&[sdr], true, false, true), Some((sdr, false)));
        assert_eq!(choose_surface_format(&[sdr, pq10, pq16], true, false, false), Some((sdr, false)));

        // Transparent HDR avoids 2-bit alpha A2B10G10R10: uses FP16 PQ when available, else SDR.
        assert_eq!(choose_surface_format(&[sdr, pq10, pq16], true, true, true), Some((pq16, true)));
        assert_eq!(choose_surface_format(&[sdr, pq10], true, true, true), Some((sdr, false)));
    }

    #[test]
    fn hdr_metadata_for_params_computes_bt2020_primaries_and_clamps_luminance() {
        let def = hdr_metadata_for_params([203.0 / 80.0, 9.9625]);
        assert!((def.display_primary_red.x - 0.708).abs() < 1e-6);
        assert!((def.display_primary_red.y - 0.292).abs() < 1e-6);
        assert!((def.display_primary_green.x - 0.170).abs() < 1e-6);
        assert!((def.display_primary_green.y - 0.797).abs() < 1e-6);
        assert!((def.display_primary_blue.x - 0.131).abs() < 1e-6);
        assert!((def.display_primary_blue.y - 0.046).abs() < 1e-6);
        assert!((def.white_point.x - 0.3127).abs() < 1e-6);
        assert!((def.white_point.y - 0.3290).abs() < 1e-6);
        assert_eq!(def.max_luminance, 1000.0);
        assert_eq!(def.min_luminance, 0.0);
        assert_eq!(def.max_content_light_level, 1000.0);
        assert_eq!(def.max_frame_average_light_level, 203.0);

        let plasma_300 = hdr_metadata_for_params([203.0 / 80.0, 5.920833]);
        assert_eq!(plasma_300.max_luminance, 676.0);
        assert_eq!(plasma_300.max_content_light_level, 676.0);
        assert_eq!(plasma_300.max_frame_average_light_level, 203.0);

        let low = hdr_metadata_for_params([0.0, 0.0]);
        assert_eq!(low.max_luminance, 203.0);
        assert_eq!(low.max_content_light_level, 203.0);
        assert_eq!(low.max_frame_average_light_level, 203.0);

        let high = hdr_metadata_for_params([203.0 / 80.0, 200.0]);
        assert_eq!(high.max_luminance, 10000.0);
        assert_eq!(high.max_content_light_level, 10000.0);
        assert_eq!(high.max_frame_average_light_level, 203.0);

        let nan = hdr_metadata_for_params([f32::NAN, 1.0]);
        assert_eq!(nan.max_luminance, 203.0);
    }

    #[test]
    fn sdr_surface_format_prefers_srgb_nonlinear_over_other_colorspaces() {
        let bgra_linear = vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_UNORM, color_space: vk::ColorSpaceKHR::BT709_LINEAR_EXT };
        let bgra_p3 = vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_UNORM, color_space: vk::ColorSpaceKHR::DISPLAY_P3_NONLINEAR_EXT };
        let bgra_pq = vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_UNORM, color_space: vk::ColorSpaceKHR::HDR10_ST2084_EXT };
        let rgba_srgb = vk::SurfaceFormatKHR { format: vk::Format::R8G8B8A8_UNORM, color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR };
        let bgra_srgb = vk::SurfaceFormatKHR { format: vk::Format::B8G8R8A8_UNORM, color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR };
        let rgba_p3 = vk::SurfaceFormatKHR { format: vk::Format::R8G8B8A8_UNORM, color_space: vk::ColorSpaceKHR::DISPLAY_P3_NONLINEAR_EXT };
        let fp16_srgb = vk::SurfaceFormatKHR { format: vk::Format::R16G16B16A16_SFLOAT, color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR };
        let fp16_hdr = vk::SurfaceFormatKHR { format: vk::Format::R16G16B16A16_SFLOAT, color_space: vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT };
        let pq10 = vk::SurfaceFormatKHR { format: vk::Format::A2B10G10R10_UNORM_PACK32, color_space: vk::ColorSpaceKHR::HDR10_ST2084_EXT };

        // Prefer (B8G8R8A8_UNORM, SRGB_NONLINEAR) even when non-sRGB BGRA or sRGB RGBA appear earlier.
        assert_eq!(choose_surface_format(&[bgra_linear, rgba_srgb, bgra_srgb], true, false, false), Some((bgra_srgb, false)));
        // Exclude FP16 and HDR color spaces from SDR fallback even when listed first.
        assert_eq!(choose_surface_format(&[fp16_srgb, pq10, bgra_pq, bgra_p3, rgba_srgb], true, false, false), Some((rgba_srgb, false)));
        assert_eq!(choose_surface_format(&[fp16_hdr, pq10, bgra_pq, rgba_p3], true, false, false), Some((rgba_p3, false)));
        // Next prefer SDR B8G8R8A8_UNORM if no SRGB_NONLINEAR exists (never BGRA+PQ).
        assert_eq!(choose_surface_format(&[bgra_pq, rgba_p3, bgra_p3], true, false, false), Some((bgra_p3, false)));
        // Only fall back to FP16 when no non-FP16 SDR format exists, still marking hdr = false.
        assert_eq!(choose_surface_format(&[fp16_srgb], true, false, false), Some((fp16_srgb, false)));
        assert_eq!(choose_surface_format(&[], true, false, false), None);
    }

    #[test]
    fn msaa_parses_we_values_and_defaults_to_none() {
        assert_eq!(Msaa::default(), Msaa::None);
        for (v, want) in [
            (json!("none"), Msaa::None),
            (json!("x2"), Msaa::X2),
            (json!("x4"), Msaa::X4),
            (json!("x8"), Msaa::X8),
            (json!("X4"), Msaa::None),
            (json!("4x"), Msaa::None),
            (json!("nope"), Msaa::None),
            (json!(4), Msaa::None),
        ] {
            assert_eq!(Msaa::parse(Some(&v)), want, "{v}");
        }
        assert_eq!(Msaa::parse(None), Msaa::None);
        assert_eq!(
            [Msaa::None.count(), Msaa::X2.count(), Msaa::X4.count(), Msaa::X8.count()],
            [1, 2, 4, 8]
        );
    }

    #[test]
    fn msaa_clamps_to_supported_sample_count_mask() {
        let all = vk::SampleCountFlags::TYPE_1
            | vk::SampleCountFlags::TYPE_2
            | vk::SampleCountFlags::TYPE_4
            | vk::SampleCountFlags::TYPE_8;
        let up_to_4 = vk::SampleCountFlags::TYPE_1
            | vk::SampleCountFlags::TYPE_2
            | vk::SampleCountFlags::TYPE_4;
        let up_to_2 = vk::SampleCountFlags::TYPE_1 | vk::SampleCountFlags::TYPE_2;
        let only_1 = vk::SampleCountFlags::TYPE_1;
        let sparse_1_8 = vk::SampleCountFlags::TYPE_1 | vk::SampleCountFlags::TYPE_8;

        assert_eq!(Msaa::None.resolve_samples(all), vk::SampleCountFlags::TYPE_1);
        assert_eq!(Msaa::X2.resolve_samples(all), vk::SampleCountFlags::TYPE_2);
        assert_eq!(Msaa::X4.resolve_samples(all), vk::SampleCountFlags::TYPE_4);
        assert_eq!(Msaa::X8.resolve_samples(all), vk::SampleCountFlags::TYPE_8);

        assert_eq!(Msaa::X8.resolve_samples(up_to_4), vk::SampleCountFlags::TYPE_4);
        assert_eq!(Msaa::X4.resolve_samples(up_to_2), vk::SampleCountFlags::TYPE_2);
        assert_eq!(Msaa::X8.resolve_samples(up_to_2), vk::SampleCountFlags::TYPE_2);
        assert_eq!(Msaa::X2.resolve_samples(only_1), vk::SampleCountFlags::TYPE_1);
        assert_eq!(Msaa::X8.resolve_samples(vk::SampleCountFlags::empty()), vk::SampleCountFlags::TYPE_1);

        // Sparse mask: never rounds up from X4 to TYPE_8.
        assert_eq!(Msaa::X4.resolve_samples(sparse_1_8), vk::SampleCountFlags::TYPE_1);
        assert_eq!(Msaa::X8.resolve_samples(sparse_1_8), vk::SampleCountFlags::TYPE_8);

        // Combined color & depth mask intersection.
        let color = up_to_4 | vk::SampleCountFlags::TYPE_8;
        let depth = up_to_4;
        assert_eq!(Msaa::X8.resolve_samples(color & depth), vk::SampleCountFlags::TYPE_4);
    }

    #[test]
    fn summarize_vk_memory_budget_filters_device_local_and_zero_budgets() {
        let mib = 1024 * 1024;
        let mut mem = vk::PhysicalDeviceMemoryProperties::default();
        let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();

        // Empty heap list.
        assert_eq!(summarize_vk_memory_budget(&mem, &budget), None);

        // Only host-visible (non-DEVICE_LOCAL) heap.
        mem.memory_heap_count = 1;
        mem.memory_heaps[0].flags = vk::MemoryHeapFlags::empty();
        budget.heap_usage[0] = 1000 * mib;
        budget.heap_budget[0] = 4000 * mib;
        assert_eq!(summarize_vk_memory_budget(&mem, &budget), None);

        // Partial heaps: skip non-DEVICE_LOCAL and zero-budget DEVICE_LOCAL heaps, sum the rest.
        mem.memory_heap_count = 4;
        mem.memory_heaps[0].flags = vk::MemoryHeapFlags::DEVICE_LOCAL;
        budget.heap_usage[0] = 3000 * mib;
        budget.heap_budget[0] = 4000 * mib;

        mem.memory_heaps[1].flags = vk::MemoryHeapFlags::empty();
        budget.heap_usage[1] = 8000 * mib;
        budget.heap_budget[1] = 16000 * mib;

        mem.memory_heaps[2].flags = vk::MemoryHeapFlags::DEVICE_LOCAL;
        budget.heap_usage[2] = 500 * mib;
        budget.heap_budget[2] = 0;

        mem.memory_heaps[3].flags = vk::MemoryHeapFlags::DEVICE_LOCAL;
        budget.heap_usage[3] = 200 * mib;
        budget.heap_budget[3] = 256 * mib;

        assert_eq!(
            summarize_vk_memory_budget(&mem, &budget),
            Some(VramUsage { used_bytes: 3200 * mib, budget_bytes: 4256 * mib })
        );

        // Over-budget heap preserves exact usage above budget.
        mem.memory_heap_count = 1;
        budget.heap_usage[0] = 5000 * mib;
        budget.heap_budget[0] = 4000 * mib;
        assert_eq!(
            summarize_vk_memory_budget(&mem, &budget),
            Some(VramUsage { used_bytes: 5000 * mib, budget_bytes: 4000 * mib })
        );

        // Out-of-bounds memory_heap_count clamps safely to MAX_MEMORY_HEAPS.
        let mut clamped_mem = vk::PhysicalDeviceMemoryProperties::default();
        let mut clamped_budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        clamped_mem.memory_heap_count = u32::MAX;
        clamped_mem.memory_heaps[0].flags = vk::MemoryHeapFlags::DEVICE_LOCAL;
        clamped_budget.heap_usage[0] = 5000 * mib;
        clamped_budget.heap_budget[0] = 4000 * mib;
        assert_eq!(
            summarize_vk_memory_budget(&clamped_mem, &clamped_budget),
            Some(VramUsage { used_bytes: 5000 * mib, budget_bytes: 4000 * mib })
        );
    }

    #[test]
    fn read_sysfs_vram_parses_matching_cards_and_rejects_bad_files() {
        let root = std::env::temp_dir().join(format!("rust_lwpe_vram_sysfs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write_card = |name: &str, vid: Option<&str>, did: Option<&str>, used: Option<&str>, total: Option<&str>| {
            let dev = root.join(name).join("device");
            std::fs::create_dir_all(&dev).unwrap();
            if let Some(v) = vid { std::fs::write(dev.join("vendor"), v).unwrap(); }
            if let Some(d) = did { std::fs::write(dev.join("device"), d).unwrap(); }
            if let Some(u) = used { std::fs::write(dev.join("mem_info_vram_used"), u).unwrap(); }
            if let Some(t) = total { std::fs::write(dev.join("mem_info_vram_total"), t).unwrap(); }
        };

        // Connector directory and missing dir are ignored safely.
        assert_eq!(read_sysfs_vram(&root.join("missing"), None), None);
        write_card("card0-DP-1", Some("0x1002\n"), Some("0x1234\n"), Some("100\n"), Some("200\n"));
        assert_eq!(read_sysfs_vram(&root, None), None);

        // Zero total, non-numeric, and oversized values are skipped.
        write_card("card0", Some("0x1002\n"), Some("0x1111\n"), Some("100\n"), Some("0\n"));
        write_card("card1", Some("0x1002\n"), Some("0x2222\n"), Some("notnum\n"), Some("1000\n"));
        write_card("card2", Some("0x1002\n"), Some("0x3333\n"), Some(&"9".repeat(MAX_SYSFS_BYTES + 1)), Some("1000\n"));
        assert_eq!(read_sysfs_vram(&root, None), None);

        // Valid cards: matching by vendor/device picks the right GPU and ignores others.
        write_card("card3", Some("0x1002\n"), Some("0xaaaa\n"), Some("1073741824\n"), Some("4294967296\n"));
        write_card("card4", Some("0x10de\n"), Some("0xbbbb\n"), Some("8000000000\n"), Some("8589934592\n"));
        assert_eq!(
            read_sysfs_vram(&root, None),
            Some(VramUsage { used_bytes: 1_073_741_824, budget_bytes: 4_294_967_296 })
        );
        assert_eq!(
            read_sysfs_vram(&root, Some((0x10de, 0xbbbb))),
            Some(VramUsage { used_bytes: 8_000_000_000, budget_bytes: 8_589_934_592 })
        );
        assert_eq!(read_sysfs_vram(&root, Some((0x8086, 0x9999))), None);

        // Two identical GPUs sharing vendor/device IDs are ambiguous and return None.
        write_card("card5", Some("0x10de\n"), Some("0xbbbb\n"), Some("2000000000\n"), Some("8589934592\n"));
        assert_eq!(read_sysfs_vram(&root, Some((0x10de, 0xbbbb))), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn blit_dst_offsets_flips_x_horizontally() {
        let normal = blit_dst_rect_offsets([0, 0, 1920, 1080], false);
        assert_eq!((normal[0].x, normal[0].y, normal[0].z), (0, 0, 0));
        assert_eq!((normal[1].x, normal[1].y, normal[1].z), (1920, 1080, 1));
        let flipped = blit_dst_rect_offsets([0, 0, 1920, 1080], true);
        assert_eq!((flipped[0].x, flipped[0].y, flipped[0].z), (1920, 0, 0));
        assert_eq!((flipped[1].x, flipped[1].y, flipped[1].z), (0, 1080, 1));

        let sub = blit_dst_rect_offsets([960, 100, 960, 540], false);
        assert_eq!((sub[0].x, sub[0].y, sub[0].z), (960, 100, 0));
        assert_eq!((sub[1].x, sub[1].y, sub[1].z), (1920, 640, 1));
        let sub_flip = blit_dst_rect_offsets([960, 100, 960, 540], true);
        assert_eq!((sub_flip[0].x, sub_flip[0].y, sub_flip[0].z), (1920, 100, 0));
        assert_eq!((sub_flip[1].x, sub_flip[1].y, sub_flip[1].z), (960, 640, 1));
    }
}

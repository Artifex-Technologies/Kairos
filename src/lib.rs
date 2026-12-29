//! Kairos: frame generation as a Vulkan layer (see DESIGN.md). Named on 2026-11-07 for the god of the right moment: the frames
//! it adds are the moments between the game's own (it was "labyrinth-framegen" until then).
//!
//! The layer sits between a game and the driver. It sees every frame the game presents (vkQueuePresentKHR) and, for each one,
//! presents `multiplier - 1` frames of its own first, so the screen shows more frames than the game draws.
//!
//! The frames in between are made from the previous game frame and this one along the estimated motion (gen.rs, shaders/).
//! FIFO presentation shows one image per refresh, so the game is held to refresh / multiplier and the screen gets the full
//! refresh. If the generator cannot be made (memory, formats), the added frames are copies of the game's frame. If the driver
//! refuses anything else they need, that swapchain goes on without them, and the next one the game makes starts afresh. While
//! the screen gives no images back (a hidden window), the game's frames go without added ones.
//!
//! Off unless asked for: the manifest loads it only with ENABLE_KAIROS=1. Settings (environment, for now):
//! KAIROS_MULTIPLIER (2..4, default 2), KAIROS_LOG=1 (rates every two seconds, on stderr),
//! KAIROS_MODE=copy (copies instead of generated frames, to compare). Each is also read under its old name
//! (LABYRINTH_FRAMEGEN_...), so launch options written before the rename keep working.

#![allow(clippy::missing_safety_doc)]

mod gen;
mod loader;
mod modes;
#[cfg(test)]
mod standin;

/// A setting from the environment: KAIROS_<name>, or its name from before the rename, LABYRINTH_FRAMEGEN_<name>.
fn setting(name: &str) -> Result<String, std::env::VarError> {
    std::env::var(format!("KAIROS_{name}")).or_else(|_| std::env::var(format!("LABYRINTH_FRAMEGEN_{name}")))
}

/// [`setting`], as an OS string (a path).
fn setting_os(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("KAIROS_{name}")).or_else(|| std::env::var_os(format!("LABYRINTH_FRAMEGEN_{name}")))
}

use ash::vk;
use ash::vk::Handle;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use loader::*;

/// Frames in flight the layer keeps its own objects for.
const SLOTS: usize = 4;
const MAX_MULTIPLIER: u32 = 4;
/// How long a present waits for the images to draw its added frames into, all of them together. This wait is what holds a fast game
/// to the screen, one image per refresh, so it must not run out in ordinary play: four refreshes of a film's 24 a second are 167 ms.
/// It is also shorter than the second or so that compositors let pass between two frames of a hidden window.
const PATIENCE: Duration = Duration::from_millis(500);

pub fn multiplier() -> u32 {
    static M: OnceLock<u32> = OnceLock::new();
    *M.get_or_init(|| parse_multiplier(setting("MULTIPLIER").ok().as_deref()))
}

/// The multiplier asked for: 2 to MAX_MULTIPLIER, 2 when missing or not understood.
pub fn parse_multiplier(v: Option<&str>) -> u32 {
    v.and_then(|s| s.trim().parse::<u32>().ok()).filter(|m| (2..=MAX_MULTIPLIER).contains(m)).unwrap_or(2)
}

fn copy_mode() -> bool {
    static C: OnceLock<bool> = OnceLock::new();
    *C.get_or_init(|| setting("MODE").is_ok_and(|v| v == "copy"))
}

/// KAIROS_DEBUG: `flow` shows the estimated motion as colour in the added frames, `mark` puts a magenta square in
/// their top left corner (for telling them apart in screenshots). 0 = off, 1 = flow, 2 = mark.
fn debug_mode() -> i32 {
    static D: OnceLock<i32> = OnceLock::new();
    *D.get_or_init(|| match setting("DEBUG").as_deref() {
        Ok("flow") => 1,
        Ok("mark") => 2,
        _ => 0,
    })
}

fn logging() -> bool {
    static L: OnceLock<bool> = OnceLock::new();
    *L.get_or_init(|| setting("LOG").is_ok_and(|v| v == "1"))
}

macro_rules! log {
    ($($t:tt)*) => { if logging() { log_line(&format!($($t)*)); } };
}

/// A log line on stderr, or appended to KAIROS_LOG_FILE (a game under Proton has no stderr anyone sees).
fn log_line(msg: &str) {
    static FILE: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    let file = FILE.get_or_init(|| {
        let path = setting_os("LOG_FILE")?;
        std::fs::OpenOptions::new().create(true).append(true).open(path).ok().map(Mutex::new)
    });
    let line = format!("[kairos {}] {msg}\n", std::process::id());
    match file {
        Some(f) => {
            use std::io::Write;
            let _ = f.lock().map(|mut f| f.write_all(line.as_bytes()));
        }
        None => eprint!("{line}"),
    }
}

/// What a dispatchable handle's loader table is: the key the loader itself uses to tell devices (and their queues) apart.
unsafe fn key<H: Handle>(h: H) -> usize {
    *(h.as_raw() as *const usize)
}

struct InstanceData {
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    inst: ash::Instance,
    surface: ash::khr::surface::InstanceFn,
}

struct DeviceData {
    handle: vk::Device,
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
    dev: ash::Device,
    swap: ash::khr::swapchain::DeviceFn,
    /// for what a surface allows; None: not known, and the driver says so when a swapchain is made
    surface: Option<(vk::PhysicalDevice, ash::khr::surface::InstanceFn)>,
    set_loader_data: Option<SetDeviceLoaderData>,
    mem: vk::PhysicalDeviceMemoryProperties,
    /// nanoseconds per timestamp tick
    ts_period: f32,
    /// frames shown per game frame
    multiplier: u32,
    /// queue -> its family (from vkGetDeviceQueue / vkGetDeviceQueue2)
    families: Mutex<HashMap<u64, u32>>,
}

/// The layer's own objects for one frame in flight.
#[derive(Default)]
struct Slot {
    fence: vk::Fence,
    cmd: vk::CommandBuffer,
    /// one per generated frame: signalled when the image is acquired
    acquired: Vec<vk::Semaphore>,
    /// the card has a submission that will signal the fence: only then may it be waited for
    used: bool,
    /// GPU timestamps (only with KAIROS_LOG=1): see TIMES
    queries: vk::QueryPool,
    timed: bool,
}

/// The timestamps written per game frame, and what lies between them.
const STAMPS: u32 = 6;
pub const TIMES: [&str; 5] = ["copy in", "brightness", "motion", "smoothing", "frames out"];

struct SwapchainData {
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    layers: u32,
    /// made on the first present (the queue family is known then)
    pool: vk::CommandPool,
    slots: Vec<Slot>,
    /// one per image, the game's own too: signalled when it may be shown. That the present waiting for it is over, only the image
    /// coming back tells, so it goes by the image and not by the slot
    ready: Vec<vk::Semaphore>,
    gen: Option<gen::Gen>,
    /// no more added frames, for good: a call has failed, and what that leaves behind (semaphores nobody waits for, images nobody
    /// shows) goes only with the swapchain; or the game has replaced this one, so it may not be asked for images any more
    given_up: bool,
    /// while the screen gives no images back, as when nobody sees the window: how often each was shown since a wait for one ran out
    stalled: Option<Vec<u32>>,
    next: usize,
    /// rate counting
    since: Instant,
    game_frames: u32,
    shown_frames: u32,
    /// GPU time per step (ms, summed) and how many frames were timed
    gpu: [f64; 5],
    gpu_frames: u32,
}

impl SwapchainData {
    fn give_up(&mut self, why: vk::Result) {
        if !std::mem::replace(&mut self.given_up, true) {
            log!("no more added frames for this swapchain ({why:?})");
        }
    }
}

/// Whether an image was neither acquired nor shown ("suboptimal" is no failure).
fn failed(r: vk::Result) -> bool {
    r != vk::Result::SUCCESS && r != vk::Result::SUBOPTIMAL_KHR
}

#[derive(Default)]
struct State {
    instances: HashMap<usize, InstanceData>,
    devices: HashMap<usize, Arc<DeviceData>>,
    /// by device and handle; each behind a lock of its own, which a present holds until the driver is done with it
    swapchains: HashMap<(usize, u64), Arc<Mutex<SwapchainData>>>,
}

/// All the layer knows, behind the one lock that every thread of the game needs: held only to look something up or to note it,
/// never through a call to the driver, which can take as long as a window stays hidden.
fn state() -> MutexGuard<'static, State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    locked(S.get_or_init(Default::default))
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn device_data(k: usize) -> Option<Arc<DeviceData>> {
    state().devices.get(&k).cloned()
}

fn swapchain_data(k: usize, swapchain: vk::SwapchainKHR) -> Option<Arc<Mutex<SwapchainData>>> {
    state().swapchains.get(&(k, swapchain.as_raw())).cloned()
}

// --- the loader's entry point ---------------------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "system" fn vkNegotiateLoaderLayerInterfaceVersion(p: *mut NegotiateLayerInterface) -> vk::Result {
    let Some(n) = p.as_mut() else { return vk::Result::ERROR_INITIALIZATION_FAILED };
    if n.version < 2 {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    }
    n.version = 2;
    n.gipa = Some(get_instance_proc_addr);
    n.gdpa = Some(get_device_proc_addr);
    n.gpdpa = None;
    vk::Result::SUCCESS
}

fn hook(name: &CStr) -> vk::PFN_vkVoidFunction {
    unsafe {
        Some(match name.to_bytes() {
            b"vkGetInstanceProcAddr" => {
                std::mem::transmute::<vk::PFN_vkGetInstanceProcAddr, unsafe extern "system" fn()>(get_instance_proc_addr)
            }
            b"vkGetDeviceProcAddr" => std::mem::transmute::<vk::PFN_vkGetDeviceProcAddr, unsafe extern "system" fn()>(get_device_proc_addr),
            b"vkCreateInstance" => std::mem::transmute::<vk::PFN_vkCreateInstance, unsafe extern "system" fn()>(create_instance),
            b"vkDestroyInstance" => std::mem::transmute::<vk::PFN_vkDestroyInstance, unsafe extern "system" fn()>(destroy_instance),
            b"vkCreateDevice" => std::mem::transmute::<vk::PFN_vkCreateDevice, unsafe extern "system" fn()>(create_device),
            b"vkDestroyDevice" => std::mem::transmute::<vk::PFN_vkDestroyDevice, unsafe extern "system" fn()>(destroy_device),
            b"vkGetDeviceQueue" => std::mem::transmute::<vk::PFN_vkGetDeviceQueue, unsafe extern "system" fn()>(get_device_queue),
            b"vkGetDeviceQueue2" => std::mem::transmute::<vk::PFN_vkGetDeviceQueue2, unsafe extern "system" fn()>(get_device_queue2),
            b"vkCreateSwapchainKHR" => std::mem::transmute::<vk::PFN_vkCreateSwapchainKHR, unsafe extern "system" fn()>(create_swapchain),
            b"vkDestroySwapchainKHR" => {
                std::mem::transmute::<vk::PFN_vkDestroySwapchainKHR, unsafe extern "system" fn()>(destroy_swapchain)
            }
            b"vkQueuePresentKHR" => std::mem::transmute::<vk::PFN_vkQueuePresentKHR, unsafe extern "system" fn()>(queue_present),
            _ => return None,
        })
    }
}

const DEVICE_HOOKS: [&[u8]; 8] = [
    b"vkGetDeviceProcAddr",
    b"vkDestroyDevice",
    b"vkGetDeviceQueue",
    b"vkGetDeviceQueue2",
    b"vkCreateSwapchainKHR",
    b"vkDestroySwapchainKHR",
    b"vkQueuePresentKHR",
    b"vkCreateDevice",
];

unsafe extern "system" fn get_instance_proc_addr(instance: vk::Instance, name: *const c_char) -> vk::PFN_vkVoidFunction {
    let n = CStr::from_ptr(name);
    if let Some(f) = hook(n) {
        return Some(f);
    }
    // (without an instance only what the loader answers itself can be asked for)
    if instance.is_null() {
        return None;
    }
    let next = state().instances.get(&key(instance)).map(|i| i.next_gipa);
    next.and_then(|gipa| gipa(instance, name))
}

unsafe extern "system" fn get_device_proc_addr(device: vk::Device, name: *const c_char) -> vk::PFN_vkVoidFunction {
    let n = CStr::from_ptr(name);
    if DEVICE_HOOKS.contains(&n.to_bytes()) {
        if let Some(f) = hook(n) {
            return Some(f);
        }
    }
    if device.is_null() {
        return None;
    }
    let next = state().devices.get(&key(device)).map(|d| d.next_gdpa);
    next.and_then(|gdpa| gdpa(device, name))
}

// --- instances --------------------------------------------------------------------------------------------------------

unsafe extern "system" fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Instance,
) -> vk::Result {
    let Some(link) = find_instance_link(info) else { return vk::Result::ERROR_INITIALIZATION_FAILED };
    let next_gipa = (*(*link).u.cast::<LayerInstanceLink>()).next_gipa;
    // the next layer's links start after ours
    (*link).u = (*(*link).u.cast::<LayerInstanceLink>()).next.cast();
    let Some(create) = next_gipa(vk::Instance::null(), c"vkCreateInstance".as_ptr()) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let create: vk::PFN_vkCreateInstance = std::mem::transmute(create);
    let r = create(info, alloc, out);
    if r != vk::Result::SUCCESS {
        return r;
    }
    let instance = *out;
    let load = |name: &CStr| next_gipa(instance, name.as_ptr()).map_or(std::ptr::null(), |f| f as *const c_void);
    let inst = ash::Instance::load_with(load, instance);
    let surface = ash::khr::surface::InstanceFn::load(load);
    state().instances.insert(key(instance), InstanceData { next_gipa, inst, surface });
    log!("on (multiplier {}) in {}", multiplier(), std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default());
    r
}

unsafe extern "system" fn destroy_instance(instance: vk::Instance, alloc: *const vk::AllocationCallbacks<'_>) {
    let data = state().instances.remove(&key(instance));
    if let Some(d) = data {
        (d.inst.fp_v1_0().destroy_instance)(instance, alloc);
    }
}

// --- devices ----------------------------------------------------------------------------------------------------------

unsafe extern "system" fn create_device(
    pd: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Device,
) -> vk::Result {
    let Some(link) = find_device_link(info) else { return vk::Result::ERROR_INITIALIZATION_FAILED };
    let l = (*link).u.cast::<LayerDeviceLink>();
    let (next_gipa, next_gdpa) = ((*l).next_gipa, (*l).next_gdpa);
    (*link).u = (*l).next.cast();
    let set_loader_data = find_loader_data_callback(info);
    let Some(create) = next_gipa(vk::Instance::null(), c"vkCreateDevice".as_ptr()) else { return vk::Result::ERROR_INITIALIZATION_FAILED };
    let create: vk::PFN_vkCreateDevice = std::mem::transmute(create);
    let r = create(pd, info, alloc, out);
    if r != vk::Result::SUCCESS {
        return r;
    }
    let device = *out;
    let load = |name: &CStr| next_gdpa(device, name.as_ptr()).map_or(std::ptr::null(), |f| f as *const c_void);
    let dev = ash::Device::load_with(load, device);
    let swap = ash::khr::swapchain::DeviceFn::load(load);
    // a physical device's loader table is its instance's
    let (inst, surface) = state().instances.get(&key(pd)).map(|i| (i.inst.clone(), (pd, i.surface.clone()))).unzip();
    let mem = inst.as_ref().map(|i| i.get_physical_device_memory_properties(pd)).unwrap_or_default();
    let ts_period = inst.as_ref().map(|i| i.get_physical_device_properties(pd).limits.timestamp_period).unwrap_or(1.0);
    let data = DeviceData {
        handle: device,
        next_gdpa,
        dev,
        swap,
        surface,
        set_loader_data,
        mem,
        ts_period,
        multiplier: multiplier(),
        families: Mutex::default(),
    };
    state().devices.insert(key(device), Arc::new(data));
    r
}

unsafe extern "system" fn destroy_device(device: vk::Device, alloc: *const vk::AllocationCallbacks<'_>) {
    let k = key(device);
    let (d, gone) = {
        let mut s = state();
        let owned: Vec<(usize, u64)> = s.swapchains.keys().filter(|(of, _)| *of == k).copied().collect();
        let gone: Vec<_> = owned.iter().filter_map(|h| s.swapchains.remove(h)).collect();
        (s.devices.remove(&k), gone)
    };
    let Some(d) = d else { return };
    let _ = d.dev.device_wait_idle();
    for sc in &gone {
        free_swapchain_objects(&d, &locked(sc));
    }
    (d.dev.fp_v1_0().destroy_device)(device, alloc);
}

unsafe extern "system" fn get_device_queue(device: vk::Device, family: u32, index: u32, out: *mut vk::Queue) {
    let Some(d) = device_data(key(device)) else { return };
    (d.dev.fp_v1_0().get_device_queue)(device, family, index, out);
    if !(*out).is_null() {
        locked(&d.families).insert((*out).as_raw(), family);
    }
}

unsafe extern "system" fn get_device_queue2(device: vk::Device, info: *const vk::DeviceQueueInfo2<'_>, out: *mut vk::Queue) {
    let Some(d) = device_data(key(device)) else { return };
    (d.dev.fp_v1_1().get_device_queue2)(device, info, out);
    if !(*out).is_null() {
        locked(&d.families).insert((*out).as_raw(), (*info).queue_family_index);
    }
}

// --- swapchains -------------------------------------------------------------------------------------------------------

/// What the layer changes in a swapchain: room for the frames it adds, copies into and out of its images, and FIFO
/// presentation (one image per refresh: that is what spaces the added frames evenly). False, and nothing is changed, when the
/// surface has no room for the added frames, or allows no copies, or when the game shares its one image with the screen.
fn adjust_swapchain(info: &mut vk::SwapchainCreateInfoKHR<'_>, multiplier: u32, surface: Option<&vk::SurfaceCapabilitiesKHR>) -> bool {
    if matches!(info.present_mode, vk::PresentModeKHR::SHARED_DEMAND_REFRESH | vk::PresentModeKHR::SHARED_CONTINUOUS_REFRESH) {
        return false;
    }
    let copies = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
    // one for each added frame, and one to spare where there can be
    let mut images = info.min_image_count + multiplier;
    if let Some(s) = surface {
        // (0: as many as there is memory for)
        if s.max_image_count > 0 {
            images = images.min(s.max_image_count);
        }
        if images + 1 < info.min_image_count + multiplier || !s.supported_usage_flags.contains(copies) {
            return false;
        }
    }
    info.min_image_count = images;
    info.image_usage |= copies;
    info.present_mode = vk::PresentModeKHR::FIFO;
    true
}

unsafe extern "system" fn create_swapchain(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SwapchainKHR,
) -> vk::Result {
    let k = key(device);
    let Some(d) = device_data(k) else { return vk::Result::ERROR_INITIALIZATION_FAILED };
    let mut mine = *info;
    // replaced from here on, even if the new one cannot be made; the game may still show images it has of the old one
    if let Some(old) = swapchain_data(k, mine.old_swapchain) {
        locked(&old).given_up = true;
    }
    let surface = d.surface.as_ref().and_then(|(pd, f)| {
        let mut s = vk::SurfaceCapabilitiesKHR::default();
        let r = (f.get_physical_device_surface_capabilities_khr)(*pd, mine.surface, &mut s);
        (r == vk::Result::SUCCESS).then_some(s)
    });
    if modes::has_other_usage(mine.p_next) || !adjust_swapchain(&mut mine, d.multiplier, surface.as_ref()) {
        log!("no room for added frames, or no copies allowed; this swapchain is left alone");
        return (d.swap.create_swapchain_khr)(device, info, alloc, out);
    }
    // the modes the game may switch to at a present: it stays with FIFO (see queue_present)
    let listed = modes::changed(mine.p_next, vk::StructureType::SWAPCHAIN_PRESENT_MODES_CREATE_INFO_EXT, |_| vec![mine.present_mode]);
    match &listed {
        Ok(None) => {}
        Ok(Some(chain)) => mine.p_next = chain.first,
        Err(t) => {
            log!("the swapchain comes with something unknown ({}); this one is left alone", t.as_raw());
            return (d.swap.create_swapchain_khr)(device, info, alloc, out);
        }
    }
    let mut r = (d.swap.create_swapchain_khr)(device, &mine, alloc, out);
    if r != vk::Result::SUCCESS {
        // the surface may not allow it (too many images, no copies): the game gets its swapchain as asked, untouched
        log!("swapchain as adjusted refused ({r:?}); this one is left alone");
        return (d.swap.create_swapchain_khr)(device, info, alloc, out);
    }
    let mut n = 0u32;
    r = (d.swap.get_swapchain_images_khr)(device, *out, &mut n, std::ptr::null_mut());
    let mut images = vec![vk::Image::null(); n as usize];
    if r == vk::Result::SUCCESS {
        r = (d.swap.get_swapchain_images_khr)(device, *out, &mut n, images.as_mut_ptr());
    }
    if r != vk::Result::SUCCESS {
        // the swapchain is there all the same, and the game can use it
        log!("the swapchain's images could not be listed ({r:?}); this one gets no added frames");
        images.clear();
    }
    log!("swapchain {}x{}, {} images", mine.image_extent.width, mine.image_extent.height, images.len());
    let data = SwapchainData {
        given_up: images.is_empty(),
        images,
        extent: mine.image_extent,
        layers: mine.image_array_layers.max(1),
        pool: vk::CommandPool::null(),
        slots: vec![],
        ready: vec![],
        gen: None,
        stalled: None,
        next: 0,
        since: Instant::now(),
        game_frames: 0,
        shown_frames: 0,
        gpu: [0.0; 5],
        gpu_frames: 0,
    };
    state().swapchains.insert((k, (*out).as_raw()), Arc::new(Mutex::new(data)));
    vk::Result::SUCCESS
}

unsafe fn free_swapchain_objects(d: &DeviceData, sc: &SwapchainData) {
    for slot in &sc.slots {
        d.dev.destroy_fence(slot.fence, None);
        for s in &slot.acquired {
            d.dev.destroy_semaphore(*s, None);
        }
        if slot.queries != vk::QueryPool::null() {
            d.dev.destroy_query_pool(slot.queries, None);
        }
    }
    for s in &sc.ready {
        d.dev.destroy_semaphore(*s, None);
    }
    if sc.pool != vk::CommandPool::null() {
        d.dev.destroy_command_pool(sc.pool, None);
    }
    if let Some(g) = &sc.gen {
        g.destroy(&d.dev);
    }
}

unsafe extern "system" fn destroy_swapchain(device: vk::Device, swapchain: vk::SwapchainKHR, alloc: *const vk::AllocationCallbacks<'_>) {
    let k = key(device);
    let Some(d) = device_data(k) else { return };
    let sc = state().swapchains.remove(&(k, swapchain.as_raw()));
    let sc = sc.as_ref().map(|sc| locked(sc));
    if let Some(sc) = &sc {
        let fences: Vec<vk::Fence> = sc.slots.iter().filter(|x| x.used).map(|x| x.fence).collect();
        if !fences.is_empty() {
            let wait = || d.dev.wait_for_fences(&fences, true, u64::MAX);
            // refused for lack of memory, it says nothing about the card: once more
            let _ = wait().or_else(|_| wait());
        }
    }
    (d.swap.destroy_swapchain_khr)(device, swapchain, alloc);
    // and not before: until the swapchain is gone, a present may still wait for one of the semaphores
    if let Some(sc) = &sc {
        free_swapchain_objects(&d, sc);
    }
}

/// The objects a swapchain's added frames need, made on its first present (on the presenting queue's family).
unsafe fn prepare(d: &DeviceData, sc: &mut SwapchainData, family: u32) -> Result<(), vk::Result> {
    if sc.pool != vk::CommandPool::null() {
        return Ok(());
    }
    if !copy_mode() && sc.layers == 1 {
        match gen::Gen::new(&d.dev, &d.mem, sc.extent) {
            Ok(g) => {
                log!("generating frames at {}x{}", sc.extent.width, sc.extent.height);
                sc.gen = Some(g);
            }
            Err(e) => log!("the frame generator could not be made ({e:?}); adding copies instead"),
        }
    }
    sc.pool = d.dev.create_command_pool(
        &vk::CommandPoolCreateInfo::default().queue_family_index(family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
        None,
    )?;
    let sem = || d.dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None);
    for _ in &sc.images {
        sc.ready.push(sem()?);
    }
    let cmds = d.dev.allocate_command_buffers(
        &vk::CommandBufferAllocateInfo::default()
            .command_pool(sc.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(SLOTS as u32),
    )?;
    for cmd in cmds {
        // a command buffer is a dispatchable object: the loader's table goes into it, as for the game's own
        if let Some(set) = d.set_loader_data {
            let r = set(d.handle, cmd.as_raw() as *mut c_void);
            if r != vk::Result::SUCCESS {
                return Err(r);
            }
        }
        // in its place before it is filled, so that what there is when something fails goes with the swapchain
        sc.slots.push(Slot { cmd, ..Default::default() });
        let slot = sc.slots.last_mut().unwrap();
        for _ in 1..d.multiplier {
            slot.acquired.push(sem()?);
        }
        slot.fence = d.dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
        if logging() {
            let info = vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(STAMPS);
            slot.queries = d.dev.create_query_pool(&info, None)?;
        }
    }
    Ok(())
}

/// The whole image, same size on both sides.
fn blit_region(w: i32, h: i32) -> vk::ImageBlit {
    let sub = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
    let corners = [vk::Offset3D { x: 0, y: 0, z: 0 }, vk::Offset3D { x: w, y: h, z: 1 }];
    vk::ImageBlit { src_subresource: sub, src_offsets: corners, dst_subresource: sub, dst_offsets: corners }
}

fn color_range(layers: u32) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: layers,
    }
}

fn barrier(
    image: vk::Image,
    from: vk::ImageLayout,
    to: vk::ImageLayout,
    src: vk::AccessFlags,
    dst: vk::AccessFlags,
    layers: u32,
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .image(image)
        .old_layout(from)
        .new_layout(to)
        .src_access_mask(src)
        .dst_access_mask(dst)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(color_range(layers))
}

unsafe extern "system" fn queue_present(queue: vk::Queue, info: *const vk::PresentInfoKHR<'_>) -> vk::Result {
    let k = key(queue);
    let Some(d) = device_data(k) else { return vk::Result::ERROR_DEVICE_LOST };
    let present = d.swap.queue_present_khr;
    // a mode the game names for this frame: a swapchain of the layer's knows none but FIFO, also once it gets no more added frames
    let mut p = *info;
    let named = modes::changed(p.p_next, vk::StructureType::SWAPCHAIN_PRESENT_MODE_INFO_EXT, |named| {
        let chains = std::slice::from_raw_parts(p.p_swapchains, named.len());
        let ours = |c: &vk::SwapchainKHR| swapchain_data(k, *c).is_some();
        named.iter().zip(chains).map(|(mode, c)| if ours(c) { vk::PresentModeKHR::FIFO } else { *mode }).collect()
    });
    if let Ok(Some(chain)) = &named {
        p.p_next = chain.first;
    }
    let (p, info) = (&p, &p as *const vk::PresentInfoKHR<'_>);
    // one swapchain at a time; anything else (or a swapchain the layer left alone) goes straight through
    let known = if p.swapchain_count == 1 { swapchain_data(k, *p.p_swapchains) } else { None };
    let Some(sc) = known else {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let count = p.swapchain_count;
        ONCE.call_once(|| log!("a present the layer leaves alone ({count} swapchains, or one it did not see made)"));
        return present(queue, info);
    };
    let mut sc = locked(&sc);
    if sc.given_up {
        return present(queue, info);
    }
    let swapchain = *p.p_swapchains;
    let index = *p.p_image_indices;
    // without any the pointer may be null
    let waits = match p.wait_semaphore_count {
        0 => &[],
        n => std::slice::from_raw_parts(p.p_wait_semaphores, n as usize),
    };
    let family = locked(&d.families).get(&queue.as_raw()).copied().unwrap_or(0);
    let added = match add_frames(&d, &mut sc, queue, family, swapchain, index, waits) {
        Ok(slot) => slot,
        Err(e) => {
            sc.give_up(e);
            return present(queue, info);
        }
    };
    let ready = [sc.ready[index as usize]];
    // the game's own frame, last, after the added ones; its pNext (present ids, regions) is kept
    let mine = (*p).wait_semaphores(&ready);
    let r = present(queue, if added.is_some() { &mine } else { info });
    if failed(r) {
        sc.give_up(r);
        let no_memory = r == vk::Result::ERROR_OUT_OF_HOST_MEMORY || r == vk::Result::ERROR_OUT_OF_DEVICE_MEMORY;
        let Some(slot_i) = added.filter(|_| no_memory) else { return r };
        if signal_again(&d, &mut sc.slots[slot_i], queue, &ready, waits).is_err() {
            // the specification's answer for a present that cannot leave everything as it was
            if !p.p_results.is_null() {
                *p.p_results = vk::Result::ERROR_DEVICE_LOST;
            }
            return vk::Result::ERROR_DEVICE_LOST;
        }
        return r;
    }
    sc.game_frames += 1;
    sc.shown_frames += 1;
    let secs = sc.since.elapsed().as_secs_f32();
    if secs >= 2.0 {
        log!("game {:.0} fps, shown {:.0} fps", sc.game_frames as f32 / secs, sc.shown_frames as f32 / secs);
        if sc.gpu_frames > 0 {
            let n = sc.gpu_frames as f64;
            let parts: Vec<String> = TIMES.iter().zip(sc.gpu.iter()).map(|(name, t)| format!("{name} {:.3}", t / n)).collect();
            log!("GPU ms per game frame: {} (total {:.3})", parts.join(", "), sc.gpu.iter().sum::<f64>() / n);
            sc.gpu = [0.0; 5];
            sc.gpu_frames = 0;
        }
        sc.since = Instant::now();
        sc.game_frames = 0;
        sc.shown_frames = 0;
    }
    r
}

/// Waits until the card is done with what a slot was used for last.
unsafe fn finish(d: &DeviceData, slot: &mut Slot) -> Result<(), vk::Result> {
    if slot.used {
        d.dev.wait_for_fences(&[slot.fence], true, u64::MAX)?;
        slot.used = false;
    }
    Ok(())
}

/// Submits with the fence of a finished slot. The fence is reset here and no earlier: whoever waits for one that was reset and
/// then never submitted waits for good.
unsafe fn submit(d: &DeviceData, slot: &mut Slot, queue: vk::Queue, info: vk::SubmitInfo<'_>) -> Result<(), vk::Result> {
    d.dev.reset_fences(&[slot.fence])?;
    let r = d.dev.queue_submit(queue, &[info], slot.fence);
    // a lost device counts as a submission too, and a wait for its fences comes to an end (the specification)
    slot.used = matches!(r, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST));
    r
}

/// For a present of the game's own frame that was refused for lack of memory. By the specification nothing is touched then, and the
/// game may present the same frame again: the semaphores it waits for, used up with the added frames, are signalled once more.
/// That is waited for, as a game that drops the frame instead may destroy its semaphores at once.
unsafe fn signal_again(
    d: &DeviceData,
    slot: &mut Slot,
    queue: vk::Queue,
    ready: &[vk::Semaphore; 1],
    waits: &[vk::Semaphore],
) -> Result<(), vk::Result> {
    finish(d, slot)?;
    let info = vk::SubmitInfo::default()
        .wait_semaphores(ready)
        .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
        .signal_semaphores(waits);
    submit(d, slot, queue, info)?;
    finish(d, slot)
}

/// Acquires more images of the swapchain, one per frame to add, draws the frames in between into them (or copies the game's
/// frame) and presents them. Gives the slot used: the `ready` semaphore of the game's image is what its own frame waits for now, as
/// the game's semaphores are used up. No slot when there is no image to be had, as while nobody sees the window. Then, and after an
/// error, nothing was submitted, and the game's frame can go through as it is.
unsafe fn add_frames(
    d: &DeviceData,
    sc: &mut SwapchainData,
    queue: vk::Queue,
    family: u32,
    swapchain: vk::SwapchainKHR,
    index: u32,
    waits: &[vk::Semaphore],
) -> Result<Option<usize>, vk::Result> {
    prepare(d, sc, family)?;
    let slot_i = sc.next;
    sc.next = (sc.next + 1) % SLOTS;
    let slot = &mut sc.slots[slot_i];
    finish(d, slot)?;
    if std::mem::take(&mut slot.timed) {
        let mut t = [0u64; STAMPS as usize];
        if d.dev.get_query_pool_results(slot.queries, 0, &mut t, vk::QueryResultFlags::TYPE_64).is_ok() {
            for (i, sum) in sc.gpu.iter_mut().enumerate() {
                *sum += t[i + 1].saturating_sub(t[i]) as f64 * d.ts_period as f64 / 1e6;
            }
            sc.gpu_frames += 1;
        }
    }
    // Asking alone does not find out that images come again: a game faster than the screen takes each as it comes. But one shown twice
    // has come back in between, and when that many have, there are some besides the one on the screen and the game's own.
    if sc.stalled.as_ref().is_some_and(|shown| shown.iter().filter(|n| **n > 1).count() > d.multiplier as usize) {
        sc.stalled = None;
    }
    let give_up = Instant::now() + if sc.stalled.is_some() { Duration::ZERO } else { PATIENCE };
    let mut targets = vec![];
    for &acquired in &slot.acquired {
        let mut j = 0u32;
        let limit = give_up.saturating_duration_since(Instant::now()).as_nanos() as u64;
        let r = (d.swap.acquire_next_image_khr)(d.handle, swapchain, limit, acquired, vk::Fence::null(), &mut j);
        if r == vk::Result::TIMEOUT || r == vk::Result::NOT_READY {
            break;
        }
        if failed(r) {
            return Err(r);
        }
        targets.push(j);
    }
    if targets.len() == slot.acquired.len() {
        sc.stalled = None;
    } else {
        if sc.stalled.is_none() {
            log!("no image from the screen in {} ms: fewer added frames, or none, until they come again", PATIENCE.as_millis());
        }
        let shown = sc.stalled.get_or_insert_with(|| vec![0; sc.images.len()]);
        for &i in targets.iter().chain([&index]) {
            shown[i as usize] += 1;
        }
    }
    if targets.is_empty() {
        // not copied, so nothing can be drawn between this frame and the next
        if let Some(g) = &mut sc.gen {
            g.have_prev = false;
        }
        return Ok(None);
    }
    let game_image = sc.images[index as usize];
    let cmd = slot.cmd;
    d.dev.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
    d.dev.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
    let layers = sc.layers;
    let (w, h) = (sc.extent.width as i32, sc.extent.height as i32);
    match sc.gen.as_mut() {
        Some(g) => {
            // the game's frame into the generator's own image (a blit: sRGB becomes linear half floats)
            let frame = g.frames[g.cur].image;
            if slot.queries != vk::QueryPool::null() {
                d.dev.cmd_reset_query_pool(cmd, slot.queries, 0, STAMPS);
                d.dev.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, slot.queries, 0);
                slot.timed = g.have_prev;
            }
            let before = [
                barrier(
                    game_image,
                    vk::ImageLayout::PRESENT_SRC_KHR,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::AccessFlags::MEMORY_WRITE,
                    vk::AccessFlags::TRANSFER_READ,
                    layers,
                ),
                barrier(
                    frame,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::TRANSFER_WRITE,
                    1,
                ),
            ];
            d.dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &before,
            );
            d.dev.cmd_blit_image(
                cmd,
                game_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                frame,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[blit_region(w, h)],
                vk::Filter::NEAREST,
            );
            let ready = [barrier(
                frame,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
                1,
            )];
            d.dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &ready,
            );
            if slot.queries != vk::QueryPool::null() {
                d.dev.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, slot.queries, 1);
            }
            g.record_analysis(&d.dev, cmd, slot.queries);
            for (k, &j) in targets.iter().enumerate() {
                // the first game frame has nothing before it: its added frames are copies
                let (src, src_layout) = if g.have_prev {
                    g.record_frame(&d.dev, cmd, (k + 1) as f32 / (targets.len() + 1) as f32, k == 0);
                    (g.out.image, vk::ImageLayout::GENERAL)
                } else {
                    (game_image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                };
                let target = sc.images[j as usize];
                let pre = [barrier(
                    target,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::TRANSFER_WRITE,
                    layers,
                )];
                // from the stage that waits for the image's semaphore: before that the screen may still show the image
                d.dev.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &pre,
                );
                d.dev.cmd_blit_image(
                    cmd,
                    src,
                    src_layout,
                    target,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[blit_region(w, h)],
                    vk::Filter::NEAREST,
                );
                let post = [barrier(
                    target,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::PRESENT_SRC_KHR,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::empty(),
                    layers,
                )];
                d.dev.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &post,
                );
            }
            let back = [barrier(
                game_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::PRESENT_SRC_KHR,
                vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::empty(),
                layers,
            )];
            d.dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &back,
            );
            if slot.queries != vk::QueryPool::null() {
                d.dev.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, slot.queries, 5);
            }
            // this frame is the previous one for the next
            g.cur = 1 - g.cur;
            g.have_prev = true;
        }
        None => {
            let layers = sc.layers;
            let mut before = vec![barrier(
                game_image,
                vk::ImageLayout::PRESENT_SRC_KHR,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::MEMORY_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                layers,
            )];
            for &j in &targets {
                before.push(barrier(
                    sc.images[j as usize],
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::TRANSFER_WRITE,
                    layers,
                ));
            }
            d.dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &before,
            );
            let sub = vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: layers,
            };
            let region = vk::ImageCopy {
                src_subresource: sub,
                src_offset: vk::Offset3D::default(),
                dst_subresource: sub,
                dst_offset: vk::Offset3D::default(),
                extent: vk::Extent3D { width: sc.extent.width, height: sc.extent.height, depth: 1 },
            };
            for &j in &targets {
                d.dev.cmd_copy_image(
                    cmd,
                    game_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    sc.images[j as usize],
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            }
            let mut after = vec![barrier(
                game_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::PRESENT_SRC_KHR,
                vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::empty(),
                layers,
            )];
            for &j in &targets {
                after.push(barrier(
                    sc.images[j as usize],
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::PRESENT_SRC_KHR,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::empty(),
                    layers,
                ));
            }
            d.dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &after,
            );
        }
    }
    d.dev.end_command_buffer(cmd)?;
    let wait_sems = [waits, &slot.acquired[..targets.len()]].concat();
    let mut wait_stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; waits.len()];
    wait_stages.resize(wait_sems.len(), vk::PipelineStageFlags::TRANSFER);
    let cmds = [cmd];
    let signals: Vec<_> = targets.iter().chain([&index]).map(|&i| sc.ready[i as usize]).collect();
    let info = vk::SubmitInfo::default()
        .wait_semaphores(&wait_sems)
        .wait_dst_stage_mask(&wait_stages)
        .command_buffers(&cmds)
        .signal_semaphores(&signals);
    if let Err(e) = submit(d, slot, queue, info) {
        if !slot.used {
            return Err(e);
        }
        // the device is lost, and the game's semaphores count as used up
        sc.give_up(e);
        return Ok(Some(slot_i));
    }
    // the added frames, in order, before the game's own (FIFO shows one per refresh)
    for (&j, &ready) in targets.iter().zip(&signals) {
        let sw = [swapchain];
        let ix = [j];
        let w = [ready];
        let pi = vk::PresentInfoKHR::default().wait_semaphores(&w).swapchains(&sw).image_indices(&ix);
        let r = (d.swap.queue_present_khr)(queue, &pi);
        if failed(r) {
            sc.give_up(r);
            break;
        }
        sc.shown_frames += 1;
    }
    Ok(Some(slot_i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_multiplier_is_two_to_four() {
        assert_eq!(parse_multiplier(None), 2);
        assert_eq!(parse_multiplier(Some("3")), 3);
        assert_eq!(parse_multiplier(Some(" 4 ")), 4);
        assert_eq!(parse_multiplier(Some("1")), 2, "1 would add nothing");
        assert_eq!(parse_multiplier(Some("9")), 2, "more than four is not offered");
        assert_eq!(parse_multiplier(Some("x")), 2);
    }

    #[test]
    fn a_swapchain_gets_room_copies_and_fifo() {
        let mut i = vk::SwapchainCreateInfoKHR::default()
            .min_image_count(3)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .present_mode(vk::PresentModeKHR::MAILBOX);
        let asked = i;
        assert!(adjust_swapchain(&mut i, 2, None));
        assert_eq!(i.min_image_count, 5);
        assert!(i
            .image_usage
            .contains(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST));
        assert_eq!(i.present_mode, vk::PresentModeKHR::FIFO);
        // one image, shown while the game draws into it
        let mut shared = asked.present_mode(vk::PresentModeKHR::SHARED_CONTINUOUS_REFRESH);
        assert!(!adjust_swapchain(&mut shared, 2, None) && shared.min_image_count == 3);
        // what the surface allows: enough, just enough, too few, and no copies
        let copies = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST;
        for (most, usage, images) in [
            (0, copies, Some(5)),
            (8, copies, Some(5)),
            (4, copies, Some(4)),
            (3, copies, None),
            (0, vk::ImageUsageFlags::TRANSFER_DST, None),
        ] {
            let s = vk::SurfaceCapabilitiesKHR::default().max_image_count(most).supported_usage_flags(usage);
            let mut i = asked;
            assert_eq!(adjust_swapchain(&mut i, 2, Some(&s)).then_some(i.min_image_count), images, "at most {most}, {usage:?}");
            assert!(images.is_some() || (i.min_image_count, i.image_usage, i.present_mode) == (3, asked.image_usage, asked.present_mode));
        }
    }
}

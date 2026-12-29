//! Tests with a stand-in for the graphics driver, so without a graphics card. It keeps the state of the fences, semaphores, command
//! buffers and swapchain images it hands out, and notes what the Vulkan specification forbids and a real driver answers by hanging,
//! crashing or showing rubbish. Work counts as done only once it has been waited for, so letting go of something too early is
//! noticed as well. Every call of the layer can be answered with an error, and a call can be held up, as a hidden window does.

use super::*;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Condvar};
use std::thread::ThreadId;
use std::time::Duration;

const OK: vk::Result = vk::Result::SUCCESS;

// --- the driver ---------------------------------------------------------------------------------------------------------

struct Driver {
    /// what its device and its two queues point at: the loader's table, which here is the driver's own address
    tables: [usize; 3],
    multiplier: u32,
    now: Mutex<Now>,
    moved: Condvar,
}

#[derive(Default)]
struct Now {
    /// whether the layer is calling, not the game: only its calls are counted, and answered as `refuse` says (by number)
    layer: bool,
    calls: Vec<&'static str>,
    refuse: HashMap<usize, vk::Result>,
    lost: bool,
    /// every object there is, and the call that made it
    alive: HashMap<u64, &'static str>,
    /// signalled fences and semaphores; a semaphore also when something under way will signal it
    signalled: HashSet<u64>,
    cmds: HashMap<u64, Cmd>,
    /// the family of each queue that was asked for, and of each command pool
    families: HashMap<u64, u32>,
    /// how many images a swapchain can have (0: any number)
    most: u32,
    /// the handle the next swapchain gets: another device may have given out the same
    next_chain: Option<u64>,
    chains: HashMap<u64, Chain>,
    layouts: HashMap<u64, vk::ImageLayout>,
    /// the limits of the layer's waits for an image, and of those that brought none
    limits: Vec<u64>,
    ran_out: Vec<u64>,
    /// the moments the layer has drawn frames for, and whether it has copied the game's frame for the next ones
    moments: Vec<f32>,
    kept: bool,
    /// the swapchains' images it has drawn into, in this order
    filled: Vec<u64>,
    /// submitted, and not yet known to be done
    work: Vec<Work>,
    /// the call to hold up, for one thread, and whether it stands in it
    hold: Option<(ThreadId, &'static str)>,
    held: bool,
    /// what hung in the chain of the last swapchain or present, and the mode of the last present
    chained: Vec<vk::StructureType>,
    mode: vk::PresentModeKHR,
    /// the number the game gave its last frame
    id: u64,
    wrong: Vec<String>,
}

struct Work {
    queue: u64,
    fence: u64,
    uses: Vec<u64>,
}

#[derive(Default)]
struct Cmd {
    _table: Box<usize>,
    pool: u64,
    recording: bool,
    ready: bool,
    /// the barriers of its images: the image, the stages waited for, the layout before and after
    images: Vec<(u64, vk::PipelineStageFlags, vk::ImageLayout, vk::ImageLayout)>,
}

#[derive(Default)]
struct Chain {
    images: Vec<u64>,
    /// to be had, in no order that anybody could count on
    free: Vec<u32>,
    /// acquired by the game or the layer, each with the semaphore that says when the screen is done with it
    taken: BTreeMap<u32, u64>,
    /// the semaphores the last present of each image waits for; nothing but the image coming back says that it has
    waiting: HashMap<u32, Vec<u64>>,
    pace: Pace,
    /// presented, and not on the screen yet
    queued: VecDeque<u32>,
    /// kept by the presentation engine until the next one is shown
    screen: Option<u32>,
    /// all that was presented, in order
    shown: Vec<u32>,
    /// another swapchain was made in its place
    replaced: bool,
    state: vk::Result,
    /// the mode it was made with, and those it may switch to (none given: only that one)
    mode: vk::PresentModeKHR,
    modes: Vec<vk::PresentModeKHR>,
}

/// When a presented image comes onto the screen, which gives back the one before it.
#[derive(Default, Clone, Copy, PartialEq)]
enum Pace {
    /// at once: the game is slower than the screen
    #[default]
    AtOnce,
    /// as soon as somebody waits, and no earlier: the game is faster than the screen
    PerWait,
    /// never: nobody sees the window
    Hidden,
}

/// How the tests answer a call: with the errors in question that the specification lists for it.
fn answers(call: &str) -> &'static [vk::Result] {
    type R = vk::Result;
    match call {
        "vkAcquireNextImageKHR" => &[
            R::TIMEOUT,
            R::SUBOPTIMAL_KHR,
            R::ERROR_OUT_OF_DATE_KHR,
            R::ERROR_SURFACE_LOST_KHR,
            R::ERROR_DEVICE_LOST,
            R::ERROR_OUT_OF_HOST_MEMORY,
            R::ERROR_OUT_OF_DEVICE_MEMORY,
        ],
        "vkQueuePresentKHR" => &[
            R::SUBOPTIMAL_KHR,
            R::ERROR_OUT_OF_DATE_KHR,
            R::ERROR_SURFACE_LOST_KHR,
            R::ERROR_DEVICE_LOST,
            R::ERROR_OUT_OF_HOST_MEMORY,
            R::ERROR_OUT_OF_DEVICE_MEMORY,
        ],
        "vkCreateSwapchainKHR" => {
            &[R::ERROR_SURFACE_LOST_KHR, R::ERROR_DEVICE_LOST, R::ERROR_OUT_OF_HOST_MEMORY, R::ERROR_OUT_OF_DEVICE_MEMORY]
        }
        "vkQueueSubmit" | "vkWaitForFences" => &[R::ERROR_DEVICE_LOST, R::ERROR_OUT_OF_HOST_MEMORY, R::ERROR_OUT_OF_DEVICE_MEMORY],
        "vkResetFences" | "vkResetCommandBuffer" => &[R::ERROR_OUT_OF_DEVICE_MEMORY],
        _ => &[R::ERROR_OUT_OF_HOST_MEMORY, R::ERROR_OUT_OF_DEVICE_MEMORY],
    }
}

/// A call refused for lack of memory has touched nothing (the specification).
fn no_memory(r: vk::Result) -> bool {
    r == vk::Result::ERROR_OUT_OF_HOST_MEMORY || r == vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
}

fn went_well(r: vk::Result) -> bool {
    r == OK || r == vk::Result::SUBOPTIMAL_KHR
}

fn fresh() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The driver behind a dispatchable handle.
unsafe fn of<'a, H: Handle>(h: H) -> &'a Driver {
    &*(key(h) as *const Driver)
}

unsafe fn list<'a, T>(p: *const T, n: u32) -> &'a [T] {
    if n == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(p, n as usize)
    }
}

/// The structures in a chain, and the present modes in it.
unsafe fn chained(mut p: *const c_void) -> (Vec<vk::StructureType>, Vec<vk::PresentModeKHR>) {
    let (mut kinds, mut modes) = (vec![], vec![]);
    while !p.is_null() {
        let s = *(p as *const vk::BaseInStructure<'_>);
        kinds.push(s.s_type);
        if s.s_type == vk::StructureType::SWAPCHAIN_PRESENT_MODES_CREATE_INFO_EXT {
            let m = &*(p as *const vk::SwapchainPresentModesCreateInfoEXT<'_>);
            modes = list(m.p_present_modes, m.present_mode_count).to_vec();
        } else if s.s_type == vk::StructureType::SWAPCHAIN_PRESENT_MODE_INFO_EXT {
            let m = &*(p as *const vk::SwapchainPresentModeInfoEXT<'_>);
            modes = list(m.p_present_modes, m.swapchain_count).to_vec();
        }
        p = s.p_next as *const c_void;
    }
    (kinds, modes)
}

impl Driver {
    /// A driver and its device, which the layer knows as if it had seen it made.
    fn new(multiplier: u32) -> Arc<Driver> {
        let driver =
            Arc::new_cyclic(|me| Driver { tables: [me.as_ptr() as usize; 3], multiplier, now: Mutex::default(), moved: Condvar::new() });
        let handle = driver.device();
        let mut mem = vk::PhysicalDeviceMemoryProperties { memory_type_count: 1, ..Default::default() };
        mem.memory_types[0].property_flags = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        unsafe {
            let data = DeviceData {
                handle,
                next_gdpa: proc_addr,
                dev: ash::Device::load_with(function, handle),
                swap: ash::khr::swapchain::DeviceFn::load(function),
                surface: Some((vk::PhysicalDevice::from_raw(handle.as_raw()), ash::khr::surface::InstanceFn::load(function))),
                set_loader_data: None,
                mem,
                ts_period: 1.0,
                multiplier,
                families: Mutex::default(),
            };
            state().devices.insert(key(handle), Arc::new(data));
        }
        driver
    }

    fn device(&self) -> vk::Device {
        vk::Device::from_raw(&raw const self.tables[0] as u64)
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap()
    }

    /// The driver's state for a call that can be held up: it stands here until it is let go.
    fn enter(&self, call: &'static str) -> MutexGuard<'_, Now> {
        let mut now = self.now();
        while now.hold == Some((std::thread::current().id(), call)) {
            now.held = true;
            self.moved.notify_all();
            now = self.moved.wait(now).unwrap();
        }
        now
    }
}

impl Now {
    /// Notes a call that can fail, and says how to answer it.
    fn answer(&mut self, call: &'static str) -> vk::Result {
        let mut r = OK;
        if self.layer {
            r = self.refuse.get(&self.calls.len()).copied().unwrap_or(OK);
            self.calls.push(call);
        }
        self.lost |= r == vk::Result::ERROR_DEVICE_LOST;
        if self.lost && answers(call).contains(&vk::Result::ERROR_DEVICE_LOST) {
            r = vk::Result::ERROR_DEVICE_LOST;
        }
        r
    }

    fn make<H: Handle>(&mut self, call: &'static str, out: *mut H) -> vk::Result {
        let r = self.answer(call);
        let h = fresh();
        // after an error the handle is there to read, but is nobody's
        unsafe { *out = H::from_raw(h) };
        if r == OK {
            self.alive.insert(h, call);
        }
        r
    }

    fn unmake(&mut self, h: u64) {
        if h == 0 {
            return;
        }
        let used = self.work.iter().any(|w| w.uses.contains(&h));
        match self.alive.remove(&h) {
            None => self.wrong.push("destroys something that is not there".into()),
            Some(made) if used => self.wrong.push(format!("destroys what {made} made while the card still uses it")),
            Some(_) if self.chains.values().any(|c| c.waits_for(h)) => {
                self.wrong.push("destroys a semaphore that a present may still wait for".into());
            }
            _ => {}
        }
        self.signalled.remove(&h);
        self.cmds.retain(|_, c| c.pool != h);
    }

    /// The card is seen to be done with this submission, and so with all before it on its queue.
    fn done(&mut self, i: usize) {
        let later = self.work.split_off(i + 1);
        let queue = self.work[i].queue;
        for w in std::mem::take(&mut self.work) {
            if w.queue == queue {
                self.signalled.insert(w.fence);
            } else {
                self.work.push(w);
            }
        }
        self.work.extend(later);
    }

    fn recorded(&mut self, cmd: vk::CommandBuffer) -> &mut Cmd {
        let c = self.cmds.get_mut(&cmd.as_raw()).expect("a command buffer that is not there");
        if !c.recording {
            self.wrong.push("records into a command buffer that was not begun".into());
        }
        c
    }
}

impl Chain {
    fn waits_for(&self, semaphore: u64) -> bool {
        self.waiting.values().flatten().any(|s| *s == semaphore)
    }

    fn refresh(&mut self) {
        if let Some(i) = self.queued.pop_front() {
            self.free.extend(self.screen.replace(i));
        }
    }

    /// The answer for this swapchain: out of date, without its surface or no longer quite fitting is for good.
    fn answer(&mut self, r: vk::Result) -> vk::Result {
        if [vk::Result::SUBOPTIMAL_KHR, vk::Result::ERROR_OUT_OF_DATE_KHR, vk::Result::ERROR_SURFACE_LOST_KHR].contains(&r) {
            self.state = r;
        }
        if r == OK {
            self.state
        } else {
            r
        }
    }
}

macro_rules! objects {
    ($($create:ident $destroy:ident $call:literal $info:ident $handle:ident)*) => { $(
        unsafe extern "system" fn $create(
            device: vk::Device,
            _: *const vk::$info<'_>,
            _: *const vk::AllocationCallbacks<'_>,
            out: *mut vk::$handle,
        ) -> vk::Result {
            of(device).now().make($call, out)
        }
        unsafe extern "system" fn $destroy(device: vk::Device, h: vk::$handle, _: *const vk::AllocationCallbacks<'_>) {
            of(device).now().unmake(h.as_raw());
        }
    )* };
}
objects! {
    create_fence destroy_fence "vkCreateFence" FenceCreateInfo Fence
    create_semaphore destroy_semaphore "vkCreateSemaphore" SemaphoreCreateInfo Semaphore
    create_query_pool destroy_query_pool "vkCreateQueryPool" QueryPoolCreateInfo QueryPool
    create_image destroy_image "vkCreateImage" ImageCreateInfo Image
    allocate_memory free_memory "vkAllocateMemory" MemoryAllocateInfo DeviceMemory
    create_image_view destroy_image_view "vkCreateImageView" ImageViewCreateInfo ImageView
    create_sampler destroy_sampler "vkCreateSampler" SamplerCreateInfo Sampler
    create_set_layout destroy_set_layout "vkCreateDescriptorSetLayout" DescriptorSetLayoutCreateInfo DescriptorSetLayout
    create_pipeline_layout destroy_pipeline_layout "vkCreatePipelineLayout" PipelineLayoutCreateInfo PipelineLayout
    create_shader_module destroy_shader_module "vkCreateShaderModule" ShaderModuleCreateInfo ShaderModule
    create_descriptor_pool destroy_descriptor_pool "vkCreateDescriptorPool" DescriptorPoolCreateInfo DescriptorPool
}

unsafe extern "system" fn create_compute_pipelines(
    device: vk::Device,
    _: vk::PipelineCache,
    _: u32,
    _: *const vk::ComputePipelineCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Pipeline,
) -> vk::Result {
    of(device).now().make("vkCreateComputePipelines", out)
}

unsafe extern "system" fn destroy_pipeline(device: vk::Device, h: vk::Pipeline, _: *const vk::AllocationCallbacks<'_>) {
    of(device).now().unmake(h.as_raw());
}

unsafe extern "system" fn image_needs(_: vk::Device, _: vk::Image, out: *mut vk::MemoryRequirements) {
    *out = vk::MemoryRequirements { size: 1, alignment: 1, memory_type_bits: 1 };
}

unsafe extern "system" fn bind_image_memory(device: vk::Device, _: vk::Image, _: vk::DeviceMemory, _: vk::DeviceSize) -> vk::Result {
    of(device).now().answer("vkBindImageMemory")
}

/// The sets go with their pool, so nobody asks for them again.
unsafe extern "system" fn allocate_descriptor_sets(
    device: vk::Device,
    _: *const vk::DescriptorSetAllocateInfo<'_>,
    _: *mut vk::DescriptorSet,
) -> vk::Result {
    of(device).now().answer("vkAllocateDescriptorSets")
}

unsafe extern "system" fn query_results(
    _: vk::Device,
    _: vk::QueryPool,
    _: u32,
    _: u32,
    _: usize,
    _: *mut c_void,
    _: vk::DeviceSize,
    _: vk::QueryResultFlags,
) -> vk::Result {
    vk::Result::NOT_READY
}

macro_rules! nothing_to_check {
    ($($name:ident($($arg:ty),*))*) => { $(unsafe extern "system" fn $name($(_: $arg),*) {})* };
}
nothing_to_check! {
    update_descriptor_sets(vk::Device, u32, *const vk::WriteDescriptorSet<'_>, u32, *const vk::CopyDescriptorSet<'_>)
    bind_pipeline(vk::CommandBuffer, vk::PipelineBindPoint, vk::Pipeline)
    bind_sets(vk::CommandBuffer, vk::PipelineBindPoint, vk::PipelineLayout, u32, u32, *const vk::DescriptorSet, u32, *const u32)
    dispatch(vk::CommandBuffer, u32, u32, u32)
    reset_queries(vk::CommandBuffer, vk::QueryPool, u32, u32)
    write_timestamp(vk::CommandBuffer, vk::PipelineStageFlags, vk::QueryPool, u32)
    copy(vk::CommandBuffer, vk::Image, vk::ImageLayout, vk::Image, vk::ImageLayout, u32, *const vk::ImageCopy)
}

/// The moment a frame in between is drawn for comes first.
unsafe extern "system" fn push_constants(
    cmd: vk::CommandBuffer,
    _: vk::PipelineLayout,
    _: vk::ShaderStageFlags,
    _: u32,
    _: u32,
    values: *const c_void,
) {
    of(cmd).now().moments.push(*values.cast());
}

unsafe extern "system" fn blit(
    cmd: vk::CommandBuffer,
    _: vk::Image,
    _: vk::ImageLayout,
    to: vk::Image,
    _: vk::ImageLayout,
    _: u32,
    _: *const vk::ImageBlit,
    _: vk::Filter,
) {
    let mut now = of(cmd).now();
    // into an image of a swapchain, or into one of its own
    if now.chains.values().any(|c| c.images.contains(&to.as_raw())) {
        now.filled.push(to.as_raw());
    } else {
        now.kept = true;
    }
}

/// Every image the layer uses goes through a barrier first, so this is where a command buffer's images are seen.
unsafe extern "system" fn pipeline_barrier(
    cmd: vk::CommandBuffer,
    after: vk::PipelineStageFlags,
    _: vk::PipelineStageFlags,
    _: vk::DependencyFlags,
    _: u32,
    _: *const vk::MemoryBarrier<'_>,
    _: u32,
    _: *const vk::BufferMemoryBarrier<'_>,
    n: u32,
    images: *const vk::ImageMemoryBarrier<'_>,
) {
    let mut now = of(cmd).now();
    now.recorded(cmd).images.extend(list(images, n).iter().map(|b| (b.image.as_raw(), after, b.old_layout, b.new_layout)));
}

unsafe extern "system" fn allocate_command_buffers(
    device: vk::Device,
    info: *const vk::CommandBufferAllocateInfo<'_>,
    out: *mut vk::CommandBuffer,
) -> vk::Result {
    let d = of(device);
    let mut now = d.now();
    let r = now.answer("vkAllocateCommandBuffers");
    if r == OK {
        for k in 0..(*info).command_buffer_count as usize {
            let table = Box::new(d.tables[0]);
            *out.add(k) = vk::CommandBuffer::from_raw(&raw const *table as u64);
            let pool = (*info).command_pool.as_raw();
            now.cmds.insert((*out.add(k)).as_raw(), Cmd { _table: table, pool, ..Default::default() });
        }
    }
    r
}

unsafe extern "system" fn reset_command_buffer(cmd: vk::CommandBuffer, _: vk::CommandBufferResetFlags) -> vk::Result {
    let mut now = of(cmd).now();
    let r = now.answer("vkResetCommandBuffer");
    if now.work.iter().any(|w| w.uses.contains(&cmd.as_raw())) {
        now.wrong.push("resets a command buffer the card still has".into());
    }
    if r == OK {
        let c = now.cmds.get_mut(&cmd.as_raw()).unwrap();
        (c.recording, c.ready) = (false, false);
        c.images.clear();
    }
    r
}

unsafe extern "system" fn begin_command_buffer(cmd: vk::CommandBuffer, _: *const vk::CommandBufferBeginInfo<'_>) -> vk::Result {
    let mut now = of(cmd).now();
    let r = now.answer("vkBeginCommandBuffer");
    now.cmds.get_mut(&cmd.as_raw()).unwrap().recording = r == OK;
    r
}

unsafe extern "system" fn end_command_buffer(cmd: vk::CommandBuffer) -> vk::Result {
    let mut now = of(cmd).now();
    let r = now.answer("vkEndCommandBuffer");
    let c = now.recorded(cmd);
    (c.recording, c.ready) = (false, r == OK);
    r
}

unsafe extern "system" fn wait_for_fences(device: vk::Device, n: u32, fences: *const vk::Fence, _: vk::Bool32, _: u64) -> vk::Result {
    let mut now = of(device).now();
    let r = now.answer("vkWaitForFences");
    if no_memory(r) {
        return r;
    }
    for f in list(fences, n) {
        if let Some(i) = now.work.iter().position(|w| w.fence == f.as_raw()) {
            now.done(i);
        } else if !now.signalled.contains(&f.as_raw()) && !now.lost {
            now.wrong.push("waits without a limit for a fence that nothing will ever signal".into());
        }
    }
    r
}

unsafe extern "system" fn reset_fences(device: vk::Device, n: u32, fences: *const vk::Fence) -> vk::Result {
    let mut now = of(device).now();
    let r = now.answer("vkResetFences");
    for f in list(fences, n) {
        if now.work.iter().any(|w| w.fence == f.as_raw()) {
            now.wrong.push("resets a fence the card still has".into());
        }
        if r == OK {
            now.signalled.remove(&f.as_raw());
        }
    }
    r
}

unsafe extern "system" fn device_wait_idle(device: vk::Device) -> vk::Result {
    let mut now = of(device).now();
    while !now.work.is_empty() {
        now.done(0);
    }
    OK
}

unsafe extern "system" fn queue_submit(queue: vk::Queue, n: u32, submits: *const vk::SubmitInfo<'_>, fence: vk::Fence) -> vk::Result {
    let mut now = of(queue).now();
    let r = now.answer("vkQueueSubmit");
    if no_memory(r) {
        return r;
    }
    // done, or the device is lost: the specification counts that as submitted too
    let Now { signalled, cmds, chains, layouts, work, wrong, families, .. } = &mut *now;
    let fence = fence.as_raw();
    if signalled.contains(&fence) || (fence != 0 && work.iter().any(|w| w.fence == fence)) {
        wrong.push("submits with a fence that was not reset".into());
    }
    let mut uses = vec![fence];
    for s in list(submits, n) {
        // the stages that wait for each semaphore
        let mut waits = HashMap::new();
        let stages = list(s.p_wait_dst_stage_mask, s.wait_semaphore_count);
        for (s, stage) in list(s.p_wait_semaphores, s.wait_semaphore_count).iter().zip(stages) {
            if !signalled.remove(&s.as_raw()) {
                wrong.push("submits a wait for a semaphore that nothing signals".into());
            }
            waits.insert(s.as_raw(), *stage);
            uses.push(s.as_raw());
        }
        for c in list(s.p_command_buffers, s.command_buffer_count) {
            let handle = c.as_raw();
            let c = cmds.get_mut(&handle).unwrap();
            if families.get(&c.pool) != families.get(&queue.as_raw()) {
                wrong.push("submits a command buffer from the pool of another queue family".into());
            }
            if !std::mem::take(&mut c.ready) {
                wrong.push("submits a command buffer that is not ready".into());
            }
            uses.extend([handle, c.pool]);
            for (image, after, from, to) in c.images.drain(..) {
                let was = layouts.insert(image, to).unwrap_or_default();
                if from != vk::ImageLayout::UNDEFINED && from != was {
                    wrong.push(format!("takes an image for {from:?} that is {was:?}"));
                }
                for chain in chains.values() {
                    let Some(i) = chain.images.iter().position(|&i| i == image) else { continue };
                    let Some(semaphore) = chain.taken.get(&(i as u32)) else {
                        wrong.push("uses a swapchain image that was not acquired".into());
                        continue;
                    };
                    let follows = |stage| after.intersects(stage) || (after | stage).contains(vk::PipelineStageFlags::ALL_COMMANDS);
                    // the first use only: whatever is done with the image later comes after it
                    if waits.remove(semaphore).is_some_and(|stage| !follows(stage)) {
                        wrong.push("changes the layout of an image the screen may still show".into());
                    }
                }
                uses.push(image);
            }
        }
        for s in list(s.p_signal_semaphores, s.signal_semaphore_count) {
            if !signalled.insert(s.as_raw()) {
                wrong.push("signals a semaphore that is signalled already".into());
            }
            if chains.values().any(|c| c.waits_for(s.as_raw())) {
                wrong.push("signals a semaphore that a present may still wait for".into());
            }
            uses.push(s.as_raw());
        }
    }
    work.push(Work { queue: queue.as_raw(), fence, uses });
    r
}

unsafe extern "system" fn create_command_pool(
    device: vk::Device,
    info: *const vk::CommandPoolCreateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::CommandPool,
) -> vk::Result {
    let mut now = of(device).now();
    let r = now.make("vkCreateCommandPool", out);
    now.families.insert((*out).as_raw(), (*info).queue_family_index);
    r
}

unsafe extern "system" fn destroy_command_pool(device: vk::Device, h: vk::CommandPool, _: *const vk::AllocationCallbacks<'_>) {
    of(device).now().unmake(h.as_raw());
}

unsafe extern "system" fn surface_limits(pd: vk::PhysicalDevice, _: vk::SurfaceKHR, out: *mut vk::SurfaceCapabilitiesKHR) -> vk::Result {
    let mut now = of(pd).now();
    let r = now.answer("vkGetPhysicalDeviceSurfaceCapabilitiesKHR");
    if r == OK {
        (*out).max_image_count = now.most;
        (*out).supported_usage_flags = vk::ImageUsageFlags::from_raw(0xff);
    }
    r
}

unsafe extern "system" fn make_swapchain(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SwapchainKHR,
) -> vk::Result {
    let mut now = of(device).enter("vkCreateSwapchainKHR");
    // the old one counts as replaced even if the new one cannot be made (the specification)
    if let Some(old) = now.chains.get_mut(&(*info).old_swapchain.as_raw()) {
        old.replaced = true;
    }
    let r = now.make("vkCreateSwapchainKHR", out);
    if r == OK {
        let n = (*info).min_image_count;
        if now.most > 0 && n > now.most {
            now.wrong.push("asks for more images than the surface allows".into());
        }
        if let Some(h) = now.next_chain.take() {
            now.alive.remove(&(*out).as_raw());
            now.alive.insert(h, "vkCreateSwapchainKHR");
            *out = vk::SwapchainKHR::from_raw(h);
        }
        let (kinds, mut modes) = chained((*info).p_next);
        let mode = (*info).present_mode;
        if modes.is_empty() {
            modes.push(mode);
        } else if !modes.contains(&mode) {
            now.wrong.push("makes a swapchain with a mode that is not in the list it comes with".into());
        }
        now.chained = kinds;
        let chain = Chain { images: (0..n).map(|_| fresh()).collect(), free: (0..n).collect(), mode, modes, ..Default::default() };
        now.chains.insert((*out).as_raw(), chain);
    }
    r
}

unsafe extern "system" fn drop_swapchain(device: vk::Device, swapchain: vk::SwapchainKHR, _: *const vk::AllocationCallbacks<'_>) {
    let mut now = of(device).now();
    if let Some(c) = now.chains.remove(&swapchain.as_raw()) {
        if now.work.iter().any(|w| c.images.iter().any(|i| w.uses.contains(i))) {
            now.wrong.push("destroys a swapchain while the card still uses its images".into());
        }
    }
    now.unmake(swapchain.as_raw());
}

unsafe extern "system" fn swapchain_images(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    n: *mut u32,
    out: *mut vk::Image,
) -> vk::Result {
    let mut now = of(device).now();
    let r = now.answer("vkGetSwapchainImagesKHR");
    if r == OK {
        let images = &now.chains[&swapchain.as_raw()].images;
        *n = images.len() as u32;
        if !out.is_null() {
            for (k, i) in images.iter().enumerate() {
                *out.add(k) = vk::Image::from_raw(*i);
            }
        }
    }
    r
}

unsafe extern "system" fn acquire_next_image(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    limit: u64,
    semaphore: vk::Semaphore,
    _: vk::Fence,
    out: *mut u32,
) -> vk::Result {
    let mut now = of(device).enter("vkAcquireNextImageKHR");
    let r = now.answer("vkAcquireNextImageKHR");
    if now.layer {
        now.limits.push(limit);
    }
    let Now { signalled, chains, work, wrong, ran_out, .. } = &mut *now;
    let semaphore = semaphore.as_raw();
    if signalled.contains(&semaphore) || work.iter().any(|w| w.uses.contains(&semaphore)) {
        wrong.push("asks for an image with a semaphore that is signalled already, or still in use".into());
    }
    let c = chains.get_mut(&swapchain.as_raw()).expect("a swapchain that is not there");
    if c.replaced {
        wrong.push("asks a swapchain for an image that has been replaced".into());
    }
    let r = c.answer(r);
    while went_well(r) && c.free.is_empty() && c.pace != Pace::Hidden && limit > 0 && !c.queued.is_empty() {
        c.refresh();
    }
    if r == vk::Result::TIMEOUT || (went_well(r) && c.free.is_empty()) {
        if limit == u64::MAX {
            wrong.push("waits without a limit for an image, and none can come back".into());
        }
        ran_out.push(limit);
        return if limit == 0 { vk::Result::NOT_READY } else { vk::Result::TIMEOUT };
    }
    if went_well(r) {
        // a different one of them each time, so that some stay unused for long
        let i = c.free.swap_remove(c.shown.len() * 7 % c.free.len());
        c.taken.insert(i, semaphore);
        c.waiting.remove(&i);
        signalled.insert(semaphore);
        *out = i;
    }
    r
}

unsafe extern "system" fn present(queue: vk::Queue, info: *const vk::PresentInfoKHR<'_>) -> vk::Result {
    let mut now = of(queue).enter("vkQueuePresentKHR");
    let r = now.answer("vkQueuePresentKHR");
    if no_memory(r) {
        return r;
    }
    let p = &*info;
    let (kinds, modes) = chained(p.p_next);
    let Now { signalled, chains, layouts, wrong, mode, chained, id, .. } = &mut *now;
    if let Some(n) = kinds.iter().position(|k| *k == vk::StructureType::PRESENT_ID_KHR) {
        let there = (0..n).fold(p.p_next, |s, _| (*(s as *const vk::BaseInStructure<'_>)).p_next as _);
        let ids = &*(there as *const vk::PresentIdKHR<'_>);
        *id = list(ids.p_present_ids, ids.swapchain_count)[0];
    }
    *chained = kinds;
    // refused or not, the semaphores are waited for and the image is given back (the specification)
    for s in list(p.p_wait_semaphores, p.wait_semaphore_count) {
        if !signalled.remove(&s.as_raw()) {
            wrong.push("presents an image that waits for a semaphore nothing signals".into());
        }
    }
    let c = chains.get_mut(&(*p.p_swapchains).as_raw()).expect("a swapchain that is not there");
    *mode = modes.first().copied().unwrap_or(c.mode);
    if !c.modes.contains(mode) {
        wrong.push("presents with a mode the swapchain was not made for".into());
    }
    let i = *p.p_image_indices;
    if c.taken.remove(&i).is_none() {
        wrong.push("presents an image that was not acquired".into());
    }
    c.waiting.insert(i, list(p.p_wait_semaphores, p.wait_semaphore_count).iter().map(|s| s.as_raw()).collect());
    if layouts.get(&c.images[i as usize]) != Some(&vk::ImageLayout::PRESENT_SRC_KHR) {
        wrong.push("presents an image that nothing was drawn into".into());
    }
    let r = c.answer(r);
    if went_well(r) {
        c.shown.push(i);
        c.queued.push_back(i);
        if c.pace == Pace::AtOnce {
            c.refresh();
        }
    } else {
        c.free.push(i);
    }
    r
}

unsafe extern "system" fn device_queue(device: vk::Device, family: u32, _: u32, out: *mut vk::Queue) {
    *out = vk::Queue::from_raw(&raw const of(device).tables[family as usize] as u64);
    of(device).enter("vkGetDeviceQueue").families.insert((*out).as_raw(), family);
}

unsafe extern "system" fn drop_device(device: vk::Device, _: *const vk::AllocationCallbacks<'_>) {
    let mut now = of(device).now();
    let mut left: Vec<&str> = now.alive.values().copied().collect();
    left.sort_unstable();
    left.dedup();
    if !left.is_empty() {
        now.wrong.push(format!("destroys the device and leaves behind what these made: {}", left.join(", ")));
    }
}

unsafe extern "system" fn proc_addr(_: vk::Device, name: *const c_char) -> vk::PFN_vkVoidFunction {
    std::mem::transmute::<*const c_void, vk::PFN_vkVoidFunction>(function(CStr::from_ptr(name)))
}

/// The driver's functions by name; ash stops the test with the name of any other the layer calls.
fn function(name: &CStr) -> *const c_void {
    match name.to_bytes() {
        b"vkCreateFence" => create_fence as vk::PFN_vkCreateFence as _,
        b"vkDestroyFence" => destroy_fence as vk::PFN_vkDestroyFence as _,
        b"vkWaitForFences" => wait_for_fences as vk::PFN_vkWaitForFences as _,
        b"vkResetFences" => reset_fences as vk::PFN_vkResetFences as _,
        b"vkCreateSemaphore" => create_semaphore as vk::PFN_vkCreateSemaphore as _,
        b"vkDestroySemaphore" => destroy_semaphore as vk::PFN_vkDestroySemaphore as _,
        b"vkCreateCommandPool" => create_command_pool as vk::PFN_vkCreateCommandPool as _,
        b"vkDestroyCommandPool" => destroy_command_pool as vk::PFN_vkDestroyCommandPool as _,
        b"vkAllocateCommandBuffers" => allocate_command_buffers as vk::PFN_vkAllocateCommandBuffers as _,
        b"vkResetCommandBuffer" => reset_command_buffer as vk::PFN_vkResetCommandBuffer as _,
        b"vkBeginCommandBuffer" => begin_command_buffer as vk::PFN_vkBeginCommandBuffer as _,
        b"vkEndCommandBuffer" => end_command_buffer as vk::PFN_vkEndCommandBuffer as _,
        b"vkCreateQueryPool" => create_query_pool as vk::PFN_vkCreateQueryPool as _,
        b"vkDestroyQueryPool" => destroy_query_pool as vk::PFN_vkDestroyQueryPool as _,
        b"vkGetQueryPoolResults" => query_results as vk::PFN_vkGetQueryPoolResults as _,
        b"vkCreateImage" => create_image as vk::PFN_vkCreateImage as _,
        b"vkDestroyImage" => destroy_image as vk::PFN_vkDestroyImage as _,
        b"vkGetImageMemoryRequirements" => image_needs as vk::PFN_vkGetImageMemoryRequirements as _,
        b"vkAllocateMemory" => allocate_memory as vk::PFN_vkAllocateMemory as _,
        b"vkFreeMemory" => free_memory as vk::PFN_vkFreeMemory as _,
        b"vkBindImageMemory" => bind_image_memory as vk::PFN_vkBindImageMemory as _,
        b"vkCreateImageView" => create_image_view as vk::PFN_vkCreateImageView as _,
        b"vkDestroyImageView" => destroy_image_view as vk::PFN_vkDestroyImageView as _,
        b"vkCreateSampler" => create_sampler as vk::PFN_vkCreateSampler as _,
        b"vkDestroySampler" => destroy_sampler as vk::PFN_vkDestroySampler as _,
        b"vkCreateDescriptorSetLayout" => create_set_layout as vk::PFN_vkCreateDescriptorSetLayout as _,
        b"vkDestroyDescriptorSetLayout" => destroy_set_layout as vk::PFN_vkDestroyDescriptorSetLayout as _,
        b"vkCreatePipelineLayout" => create_pipeline_layout as vk::PFN_vkCreatePipelineLayout as _,
        b"vkDestroyPipelineLayout" => destroy_pipeline_layout as vk::PFN_vkDestroyPipelineLayout as _,
        b"vkCreateShaderModule" => create_shader_module as vk::PFN_vkCreateShaderModule as _,
        b"vkDestroyShaderModule" => destroy_shader_module as vk::PFN_vkDestroyShaderModule as _,
        b"vkCreateComputePipelines" => create_compute_pipelines as vk::PFN_vkCreateComputePipelines as _,
        b"vkDestroyPipeline" => destroy_pipeline as vk::PFN_vkDestroyPipeline as _,
        b"vkCreateDescriptorPool" => create_descriptor_pool as vk::PFN_vkCreateDescriptorPool as _,
        b"vkDestroyDescriptorPool" => destroy_descriptor_pool as vk::PFN_vkDestroyDescriptorPool as _,
        b"vkAllocateDescriptorSets" => allocate_descriptor_sets as vk::PFN_vkAllocateDescriptorSets as _,
        b"vkUpdateDescriptorSets" => update_descriptor_sets as vk::PFN_vkUpdateDescriptorSets as _,
        b"vkCmdPipelineBarrier" => pipeline_barrier as vk::PFN_vkCmdPipelineBarrier as _,
        b"vkCmdBlitImage" => blit as vk::PFN_vkCmdBlitImage as _,
        b"vkCmdCopyImage" => copy as vk::PFN_vkCmdCopyImage as _,
        b"vkCmdBindPipeline" => bind_pipeline as vk::PFN_vkCmdBindPipeline as _,
        b"vkCmdBindDescriptorSets" => bind_sets as vk::PFN_vkCmdBindDescriptorSets as _,
        b"vkCmdPushConstants" => push_constants as vk::PFN_vkCmdPushConstants as _,
        b"vkCmdDispatch" => dispatch as vk::PFN_vkCmdDispatch as _,
        b"vkCmdResetQueryPool" => reset_queries as vk::PFN_vkCmdResetQueryPool as _,
        b"vkCmdWriteTimestamp" => write_timestamp as vk::PFN_vkCmdWriteTimestamp as _,
        b"vkQueueSubmit" => queue_submit as vk::PFN_vkQueueSubmit as _,
        b"vkDeviceWaitIdle" => device_wait_idle as vk::PFN_vkDeviceWaitIdle as _,
        b"vkGetDeviceQueue" => device_queue as vk::PFN_vkGetDeviceQueue as _,
        b"vkDestroyDevice" => drop_device as vk::PFN_vkDestroyDevice as _,
        b"vkGetPhysicalDeviceSurfaceCapabilitiesKHR" => surface_limits as vk::PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR as _,
        b"vkCreateSwapchainKHR" => make_swapchain as vk::PFN_vkCreateSwapchainKHR as _,
        b"vkDestroySwapchainKHR" => drop_swapchain as vk::PFN_vkDestroySwapchainKHR as _,
        b"vkGetSwapchainImagesKHR" => swapchain_images as vk::PFN_vkGetSwapchainImagesKHR as _,
        b"vkAcquireNextImageKHR" => acquire_next_image as vk::PFN_vkAcquireNextImageKHR as _,
        b"vkQueuePresentKHR" => present as vk::PFN_vkQueuePresentKHR as _,
        _ => std::ptr::null(),
    }
}

// --- a game on it -------------------------------------------------------------------------------------------------------

/// A game as the layer sees it: it takes an image from the driver, draws into it and presents it through the layer.
struct Game {
    driver: Arc<Driver>,
    queue: vk::Queue,
    swapchain: vk::SwapchainKHR,
    /// layers of its images: with 1 the layer makes frames in between, with 2 it adds copies
    layers: u32,
    /// it does not present a frame again that was refused for lack of memory, but lets go of it and goes on with a new swapchain
    drops: bool,
    /// it names the modes its swapchains may switch to, and one with each frame (swapchain maintenance), among other structures
    switches: bool,
    /// the fence of what it drew last
    drawn: vk::Fence,
    /// its semaphores and fences, let go of at the end
    mine: Vec<u64>,
    frame: u32,
    /// how many frames the layer has added to the last one, for which moments it drew them (none are copies of the game's frame),
    /// and whether it has copied that one for the next
    added: u32,
    moments: Vec<f32>,
    kept: bool,
    /// a frame of this swapchain, or of any, went without its added ones
    stopped: bool,
    ever_stopped: bool,
    faults: Vec<String>,
}

impl Game {
    unsafe fn new(multiplier: u32, layers: u32) -> Game {
        Game::on(Driver::new(multiplier), 1, layers)
    }

    /// A game on this device and queue (each is a family of its own, 1 or 2); two on one device are two windows of the same.
    unsafe fn on(driver: Arc<Driver>, queue: u32, layers: u32) -> Game {
        let mut q = vk::Queue::null();
        get_device_queue(driver.device(), queue, 0, &mut q);
        let (swapchain, drawn, mine, moments, faults) = Default::default();
        let (drops, switches, kept, stopped, ever_stopped) = Default::default();
        Game {
            driver,
            queue: q,
            swapchain,
            layers,
            drops,
            switches,
            drawn,
            mine,
            frame: 0,
            added: 0,
            moments,
            kept,
            stopped,
            ever_stopped,
            faults,
        }
    }

    /// Calls the layer; what the driver finds wrong meanwhile is kept with what the game was doing.
    fn layer<T>(&mut self, doing: &str, call: impl FnOnce(vk::Device) -> T) -> T {
        self.driver.now().layer = true;
        let r = call(self.driver.device());
        let mut now = self.driver.now();
        now.layer = false;
        self.faults.extend(now.wrong.drain(..).map(|w| format!("{doing}: {w}")));
        r
    }

    /// Makes a swapchain to take the place of the one it has.
    unsafe fn next_swapchain(&mut self) -> Result<vk::SwapchainKHR, vk::Result> {
        let info = vk::SwapchainCreateInfoKHR::default()
            .min_image_count(3)
            .image_extent(vk::Extent2D { width: 64, height: 64 })
            .image_array_layers(self.layers)
            .present_mode(vk::PresentModeKHR::MAILBOX)
            .old_swapchain(self.swapchain);
        let modes = [vk::PresentModeKHR::MAILBOX, vk::PresentModeKHR::IMMEDIATE];
        let mut formats = vk::ImageFormatListCreateInfo::default();
        let mut modes = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&modes);
        let mut scaling = vk::SwapchainPresentScalingCreateInfoEXT::default();
        let mut counter = vk::SwapchainCounterCreateInfoEXT::default();
        let info = if self.switches {
            info.push_next(&mut counter).push_next(&mut modes).push_next(&mut scaling).push_next(&mut formats)
        } else {
            info
        };
        let mut new = vk::SwapchainKHR::null();
        self.layer("making a swapchain", |device| create_swapchain(device, &info, std::ptr::null(), &mut new)).result()?;
        Ok(new)
    }

    /// Destroys its swapchain, once what the game itself has drawn is done, and no more than that.
    unsafe fn drop_swapchain(&mut self) {
        if !self.drawn.is_null() {
            let _ = wait_for_fences(self.driver.device(), 1, &self.drawn, vk::TRUE, u64::MAX);
        }
        let old = std::mem::take(&mut self.swapchain);
        self.layer("destroying the swapchain", |device| destroy_swapchain(device, old, std::ptr::null()));
        (self.stopped, self.kept) = (false, false);
    }

    /// Goes on with a new swapchain. Says how that went.
    unsafe fn renew(&mut self) -> vk::Result {
        let new = self.next_swapchain();
        self.drop_swapchain();
        self.swapchain = new.unwrap_or_default();
        new.err().unwrap_or(OK)
    }

    unsafe fn semaphore(&mut self) -> vk::Semaphore {
        let mut s = vk::Semaphore::null();
        let _ = create_semaphore(self.driver.device(), std::ptr::null(), std::ptr::null(), &mut s);
        self.mine.push(s.as_raw());
        s
    }

    /// Takes an image and draws into it: its number, and the semaphore to wait for before it is shown. For every third frame there
    /// is none, because the game waits for its drawing itself.
    unsafe fn draw(&mut self) -> Result<(u32, Vec<vk::Semaphore>), vk::Result> {
        self.frame += 1;
        let device = self.driver.device();
        let free = [self.semaphore()];
        let ready: Vec<vk::Semaphore> = (!self.frame.is_multiple_of(3)).then(|| self.semaphore()).into_iter().collect();
        let mut i = 0;
        let r = acquire_next_image(device, self.swapchain, u64::MAX, free[0], vk::Fence::null(), &mut i);
        if !went_well(r) {
            return Err(r);
        }
        let _ = create_fence(device, std::ptr::null(), std::ptr::null(), &mut self.drawn);
        self.mine.push(self.drawn.as_raw());
        let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
        let info = vk::SubmitInfo::default().wait_semaphores(&free).wait_dst_stage_mask(&stages).signal_semaphores(&ready);
        queue_submit(self.queue, 1, &info, self.drawn).result()?;
        if ready.is_empty() {
            wait_for_fences(device, 1, &self.drawn, vk::TRUE, u64::MAX).result()?;
        }
        let mut now = self.driver.now();
        let image = now.chains[&self.swapchain.as_raw()].images[i as usize];
        now.layouts.insert(image, vk::ImageLayout::PRESENT_SRC_KHR);
        Ok((i, ready))
    }

    /// Presents an image, and looks at what is shown: the frames the layer adds, then the game's own.
    unsafe fn show(&mut self, i: u32, ready: &[vk::Semaphore]) -> vk::Result {
        let (chains, images, queue) = ([self.swapchain], [i], self.queue);
        let mut info = vk::PresentInfoKHR::default().swapchains(&chains).image_indices(&images);
        if !ready.is_empty() {
            info = info.wait_semaphores(ready);
        }
        let (ids, modes) = ([self.frame as u64], [vk::PresentModeKHR::IMMEDIATE]);
        let mut id = vk::PresentIdKHR::default().present_ids(&ids);
        let mut mode = vk::SwapchainPresentModeInfoEXT::default().present_modes(&modes);
        let mut regions = vk::PresentRegionsKHR::default();
        let mut times = vk::PresentTimesInfoGOOGLE::default();
        if self.switches {
            info = info.push_next(&mut times).push_next(&mut mode).push_next(&mut id).push_next(&mut regions);
        }
        let (before, ran_out) = {
            let mut now = self.driver.now();
            (now.moments, now.kept, now.filled, now.limits) = (vec![], false, vec![], vec![]);
            (now.chains[&chains[0].as_raw()].shown.len(), now.ran_out.len())
        };
        let doing = format!("presenting frame {}", self.frame);
        let r = self.layer(&doing, |_| queue_present(queue, &info));
        let answered = !no_memory(r) && r != vk::Result::ERROR_DEVICE_LOST;
        if answered && ready.iter().any(|s| self.driver.now().signalled.contains(&s.as_raw())) {
            self.faults.push(format!("{doing}: nothing has waited for the game's semaphore"));
        }
        let mut shown = self.driver.now().chains[&chains[0].as_raw()].shown[before..].to_vec();
        if went_well(r) && shown.pop() != Some(i) {
            self.faults.push(format!("{doing}: the game's own frame is not the last one shown"));
        }
        if self.stopped && !shown.is_empty() {
            self.faults.push(format!("{doing}: frames are added again after something went wrong"));
        }
        let mut now = self.driver.now();
        self.added = shown.len() as u32;
        self.moments = std::mem::take(&mut now.moments);
        // one time for all of them, so there is less of it for each
        if now.limits.windows(2).any(|w| w[1] > 0 && w[1] >= w[0]) {
            self.faults.push(format!("{doing}: waits as long for every image: {:?} ns", now.limits));
        }
        let images = &now.chains[&chains[0].as_raw()].images;
        let in_order = shown.iter().zip(&now.filled).all(|(i, filled)| images[*i as usize] == *filled);
        if !self.moments.is_empty() && !in_order {
            self.faults.push(format!("{doing}: the frames in between are not shown in the order they were drawn for"));
        }
        let kept = std::mem::replace(&mut self.kept, now.kept);
        if !self.moments.is_empty() && !kept {
            self.faults.push(format!("{doing}: frames in between, and the frame before was not copied"));
        }
        // when none came for a while the next frame gets its added ones again
        if now.ran_out.len() == ran_out {
            self.stopped |= shown.len() + 1 < self.driver.multiplier as usize;
            self.ever_stopped |= self.stopped;
        }
        let even: Vec<f32> = (1..=self.added).map(|k| k as f32 / (self.added + 1) as f32).collect();
        // more drawn than shown: a call was refused in between
        if (1..=shown.len()).contains(&self.moments.len()) && self.moments != even {
            self.faults.push(format!("{doing}: {} frames in between are drawn for {:?}", self.added, self.moments));
        }
        r
    }

    fn pace(&mut self, pace: Pace) {
        if let Some(c) = self.driver.now().chains.get_mut(&self.swapchain.as_raw()) {
            c.pace = pace;
            while pace == Pace::AtOnce && !c.queued.is_empty() {
                c.refresh();
            }
        }
    }

    /// Draws up to four frames, as far as there are images, and shows them while nobody sees the window; there are images left for
    /// fewer added ones than usual, and none comes back. Then the window is seen again, and the game is faster than the screen. Says
    /// what [`Game::play`] says.
    unsafe fn hide(&mut self) -> bool {
        let hidden = self.swapchain;
        let mut ahead = vec![];
        while ahead.len() < 4 && !self.driver.now().chains[&hidden.as_raw()].free.is_empty() {
            ahead.push(self.draw());
        }
        self.pace(Pace::Hidden);
        let mut there = true;
        for drawn in ahead {
            // a frame goes with the swapchain it was drawn for
            there = there && (self.swapchain != hidden || self.present(drawn));
        }
        self.pace(Pace::PerWait);
        there
    }

    /// One frame. Says whether the game's device is still there.
    unsafe fn play(&mut self) -> bool {
        let drawn = self.draw();
        self.present(drawn)
    }

    /// Shows what was drawn, and does what a game does about the answer.
    unsafe fn present(&mut self, drawn: Result<(u32, Vec<vk::Semaphore>), vk::Result>) -> bool {
        let mut r = match drawn {
            Ok((i, ready)) => match self.show(i, &ready) {
                r if no_memory(r) && self.drops => {
                    // only its own drawing can still use its semaphores, and that is waited for
                    let _ = wait_for_fences(self.driver.device(), 1, &self.drawn, vk::TRUE, u64::MAX);
                    for s in ready {
                        self.mine.retain(|h| *h != s.as_raw());
                        self.driver.now().unmake(s.as_raw());
                    }
                    self.renew()
                }
                // nothing was shown or waited for, says the specification: the same frame can be presented again
                r if no_memory(r) => self.show(i, &ready),
                r => r,
            },
            Err(r) => r,
        };
        if r == vk::Result::ERROR_OUT_OF_DATE_KHR || r == vk::Result::ERROR_SURFACE_LOST_KHR {
            r = self.renew();
        }
        if !went_well(r) && r != vk::Result::ERROR_DEVICE_LOST {
            self.faults.push(format!("frame {} cannot be shown ({r:?})", self.frame));
        }
        r != vk::Result::ERROR_DEVICE_LOST
    }

    /// Lets go of everything, the device last, and gives all that went wrong since the first frame.
    unsafe fn end(mut self) -> Vec<String> {
        self.drop_swapchain();
        let _ = device_wait_idle(self.driver.device());
        for h in std::mem::take(&mut self.mine) {
            self.driver.now().unmake(h);
        }
        self.layer("destroying the device", |device| destroy_device(device, std::ptr::null()));
        self.faults
    }
}

/// What came of a game: the layer's calls during its first swapchain, whether a frame there went without its added ones, whether
/// the game took its device for lost, and all that went wrong.
struct Played {
    calls: Vec<&'static str>,
    stopped: bool,
    lost: bool,
    faults: Vec<String>,
}

/// Seven frames in one swapchain, which is then destroyed, and ten in the next, with the layer's calls of these numbers answered
/// so. A game that loses its device goes on with a new one. One that hides its window does it after the third frame.
fn play(multiplier: u32, layers: u32, drops: bool, hides: bool, refuse: &[(usize, vk::Result)]) -> Played {
    unsafe {
        let mut game = Game::new(multiplier, layers);
        game.drops = drops;
        game.driver.now().refuse = refuse.iter().copied().collect();
        let mut there = game.renew() == OK;
        for n in 0..7 {
            there = there && (n != 3 || !hides || game.hide()) && game.play();
        }
        game.drop_swapchain();
        let calls = std::mem::take(&mut game.driver.now().calls);
        let stopped = std::mem::take(&mut game.ever_stopped);
        game.driver.now().refuse.clear();
        let mut faults = vec![];
        let lost = !there || game.renew() != OK;
        if lost {
            faults = game.end();
            game = Game::new(multiplier, layers);
            assert_eq!(game.renew(), OK);
        }
        for _ in 0..10 {
            game.play();
        }
        if game.ever_stopped {
            game.faults.push("the next swapchain goes without added frames".into());
        }
        faults.extend(game.end());
        Played { calls, stopped, lost, faults }
    }
}

// --- the tests ----------------------------------------------------------------------------------------------------------

#[test]
fn whatever_the_driver_answers_the_game_goes_on() {
    let mut faults = vec![];
    for (multiplier, layers, hides) in (2..=MAX_MULTIPLIER).flat_map(|m| [(m, 1, false), (m, 2, false), (m, 1, true), (m, 2, true)]) {
        let kind = if layers == 1 { "frames in between" } else { "copies" };
        let kind = if hides { format!("{kind}, hidden for a while") } else { kind.into() };
        let good = play(multiplier, layers, false, hides, &[]);
        assert!(good.faults.is_empty() && !good.stopped && !good.lost, "x{multiplier}, {kind}, nothing refused: {:?}", good.faults);
        // the calls that make the frame generator, after the list of images and before the command pool
        let generator = 4..good.calls.iter().position(|c| *c == "vkCreateCommandPool").unwrap();
        for (n, call) in good.calls.iter().enumerate() {
            for (drops, &answer) in [false, true].into_iter().flat_map(|d| answers(call).iter().map(move |a| (d, a))) {
                let mut played = play(multiplier, layers, drops, hides, &[(n, answer)]);
                let harmless = [vk::Result::SUBOPTIMAL_KHR, vk::Result::TIMEOUT].contains(&answer);
                if played.stopped && (generator.contains(&n) || harmless) {
                    played.faults.push("the added frames stop, though the swapchain is as good as before".into());
                }
                faults.extend(played.faults.first().map(|f| format!("x{multiplier}, {kind}, call {n} ({call}) answers {answer:?}: {f}")));
            }
        }
    }
    assert!(faults.is_empty(), "{} tries went wrong:\n{}", faults.len(), faults.join("\n"));
}

/// Without memory to give the game its semaphores back, a present that failed for lack of memory cannot be tried again.
#[test]
fn a_present_that_cannot_be_undone_counts_as_a_lost_device() {
    let answer = vk::Result::ERROR_OUT_OF_DEVICE_MEMORY;
    let own = play(2, 1, false, false, &[]).calls.iter().rposition(|c| *c == "vkQueuePresentKHR").unwrap();
    assert!(!play(2, 1, false, false, &[(own, answer)]).lost);
    for undoing in own + 1..=own + 4 {
        let played = play(2, 1, false, false, &[(own, answer), (undoing, answer)]);
        assert!(played.lost && played.faults.is_empty(), "{:?} refused as well: {:?}", played.calls[undoing], played.faults);
    }
}

/// A swapchain counts as replaced also when none could be made in its place.
#[test]
fn a_swapchain_that_was_to_be_replaced_is_asked_for_no_more_images() {
    unsafe {
        let mut game = Game::new(2, 1);
        assert_eq!(game.renew(), OK);
        game.play();
        let (i, ready) = game.draw().unwrap();
        let at = game.driver.now().calls.len();
        // as adjusted, and as the game asked for it
        let refused = [1, 2].map(|n| (at + n, vk::Result::ERROR_OUT_OF_HOST_MEMORY));
        game.driver.now().refuse = refused.into_iter().collect();
        assert!(game.next_swapchain().is_err());
        assert_eq!((game.show(i, &ready), game.added), (OK, 0));
        assert_eq!(game.end(), [""; 0]);
    }
}

/// Two devices can give out the same number for a swapchain of theirs.
#[test]
fn a_swapchain_belongs_to_its_device() {
    unsafe {
        let (mut one, mut two) = (Game::new(2, 1), Game::new(3, 1));
        assert_eq!(one.renew(), OK);
        two.driver.now().next_chain = Some(one.swapchain.as_raw());
        assert_eq!((two.renew(), two.swapchain), (OK, one.swapchain));
        for _ in 0..4 {
            one.play();
            two.play();
            assert_eq!((one.added, two.added), (1, 2));
        }
        assert_eq!(two.end(), [""; 0]);
        one.play();
        assert_eq!(one.added, 1);
        assert_eq!(one.end(), [""; 0]);
    }
}

/// A game that ends without letting go of its swapchain: what the layer made for it goes with the device.
#[test]
fn a_device_that_goes_with_a_swapchain_left_takes_the_layers_things_along() {
    unsafe {
        let mut game = Game::new(2, 1);
        assert_eq!(game.renew(), OK);
        for _ in 0..3 {
            game.play();
        }
        let _ = device_wait_idle(game.driver.device());
        for h in std::mem::take(&mut game.mine) {
            game.driver.now().alive.remove(&h);
        }
        game.driver.now().chains.clear();
        game.layer("destroying the device", |device| destroy_device(device, std::ptr::null()));
        let left = "destroying the device: destroys the device and leaves behind what these made: vkCreateSwapchainKHR";
        assert_eq!(game.faults, [left]);
    }
}

/// A surface that allows few images: with room for the added frames they are shown, without any the game gets what it asked for.
#[test]
fn a_swapchain_has_no_more_images_than_its_surface_allows() {
    for multiplier in 2..=MAX_MULTIPLIER {
        for (most, images, added) in [(0, 3 + multiplier, multiplier - 1), (2 + multiplier, 2 + multiplier, multiplier - 1), (3, 3, 0)] {
            unsafe {
                let mut game = Game::new(multiplier, 1);
                game.driver.now().most = most;
                assert_eq!(game.renew(), OK);
                assert_eq!(game.driver.now().chains[&game.swapchain.as_raw()].images.len(), images as usize);
                for _ in 0..5 {
                    game.play();
                    assert_eq!(game.added, added, "x{multiplier}, at most {most}");
                }
                assert_eq!(game.end(), [""; 0]);
            }
        }
    }
}

/// A game that switches between present modes: with added frames each is shown with FIFO, and all else the game says stays; where there
/// is no room for added frames it shows them as it likes.
#[test]
fn a_swapchain_with_added_frames_knows_no_mode_but_fifo() {
    type T = vk::StructureType;
    type M = vk::PresentModeKHR;
    for (most, listed, mode, added) in [(0, vec![M::FIFO], M::FIFO, 1), (3, vec![M::MAILBOX, M::IMMEDIATE], M::IMMEDIATE, 0)] {
        unsafe {
            let mut game = Game::new(2, 1);
            game.switches = true;
            game.driver.now().most = most;
            for _ in 0..2 {
                assert_eq!(game.renew(), OK);
                {
                    let now = game.driver.now();
                    assert_eq!(now.chains[&game.swapchain.as_raw()].modes, listed);
                    let made = [
                        T::IMAGE_FORMAT_LIST_CREATE_INFO,
                        T::SWAPCHAIN_PRESENT_SCALING_CREATE_INFO_EXT,
                        T::SWAPCHAIN_PRESENT_MODES_CREATE_INFO_EXT,
                        T::SWAPCHAIN_COUNTER_CREATE_INFO_EXT,
                    ];
                    assert_eq!(now.chained, made);
                }
                for _ in 0..3 {
                    game.play();
                    let now = game.driver.now();
                    assert_eq!((now.mode, game.added), (mode, added));
                    let shown =
                        [T::PRESENT_REGIONS_KHR, T::PRESENT_ID_KHR, T::SWAPCHAIN_PRESENT_MODE_INFO_EXT, T::PRESENT_TIMES_INFO_GOOGLE];
                    assert_eq!((&now.chained[..], now.id), (&shown[..], game.frame as u64));
                }
            }
            // one that gets no more added frames was still made for FIFO alone
            let swapchain = swapchain_data(key(game.driver.device()), game.swapchain);
            assert_eq!(swapchain.is_some(), added > 0);
            if let Some(sc) = swapchain {
                locked(&sc).given_up = true;
                game.play();
                assert_eq!((game.driver.now().mode, game.added), (M::FIFO, 0));
            }
            assert_eq!(game.end(), [""; 0]);
        }
    }
}

/// Before the modes there is a structure the layer does not know, and so cannot copy: the swapchain is the game's.
#[test]
fn a_chain_with_something_unknown_before_the_modes_is_left_alone() {
    let list = [vk::PresentModeKHR::MAILBOX];
    let mut modes = vk::SwapchainPresentModesCreateInfoEXT::default().present_modes(&list);
    let mut unknown = vk::PresentIdKHR { s_type: vk::StructureType::from_raw(7), ..Default::default() };
    unknown.p_next = &raw mut modes as *const c_void;
    unsafe {
        let kind = vk::StructureType::SWAPCHAIN_PRESENT_MODES_CREATE_INFO_EXT;
        let r = modes::changed(&raw const unknown as *const c_void, kind, |m| m.to_vec());
        assert_eq!(r.err(), Some(unknown.s_type));
        assert!(matches!(modes::changed(&raw const unknown as *const c_void, vk::StructureType::from_raw(8), |m| m.to_vec()), Ok(None)));
        assert!(matches!(modes::changed(std::ptr::null(), kind, |m| m.to_vec()), Ok(None)));
    }
}

#[test]
fn without_an_instance_or_a_device_there_is_an_answer() {
    unsafe {
        for (name, there) in [(c"vkCreateInstance", true), (c"vkEnumerateInstanceVersion", false)] {
            assert_eq!(get_instance_proc_addr(vk::Instance::null(), name.as_ptr()).is_some(), there);
        }
        assert!(get_device_proc_addr(vk::Device::null(), c"vkQueueSubmit".as_ptr()).is_none());
    }
}

#[test]
fn a_replaced_swapchain_is_asked_for_no_more_images() {
    unsafe {
        let mut game = Game::new(3, 1);
        assert_eq!(game.renew(), OK);
        game.play();
        let (i, ready) = game.draw().unwrap();
        let next = game.next_swapchain().unwrap();
        assert_eq!(game.show(i, &ready), OK, "an image the game already had can still be shown");
        game.drop_swapchain();
        game.swapchain = next;
        game.ever_stopped = false;
        game.play();
        assert!(!game.ever_stopped, "the new swapchain gets its added frames");
        assert_eq!(game.end(), [""; 0]);
    }
}

/// A game that would go on while nobody sees its window goes on: the layer waits once, longer than a screen ever takes, and from then
/// on only asks. When images come again, the frames get their added ones again.
#[test]
fn a_hidden_window_does_not_hold_up_the_game() {
    for (multiplier, layers, pace) in
        (2..=MAX_MULTIPLIER).flat_map(|m| [(m, 1, Pace::AtOnce), (m, 1, Pace::PerWait), (m, 2, Pace::AtOnce), (m, 2, Pace::PerWait)])
    {
        unsafe {
            let mut game = Game::new(multiplier, layers);
            assert_eq!(game.renew(), OK);
            for _ in 0..3 {
                game.play();
            }
            // the layer has multiplier - 2 images left
            let ahead: Vec<_> = (0..4).map(|_| game.draw().unwrap()).collect();
            game.pace(Pace::Hidden);
            let mut added = vec![];
            for (i, ready) in ahead {
                assert_eq!(game.show(i, &ready), OK);
                added.push(game.added);
            }
            assert_eq!(added, [multiplier - 2, 0, 0, 0]);
            let limits = std::mem::take(&mut game.driver.now().ran_out);
            let four_refreshes_of_a_film = 4 * 1_000_000_000 / 24;
            assert!((four_refreshes_of_a_film..u64::MAX).contains(&limits[0]), "waits for up to {} ns", limits[0]);
            assert_eq!(limits[1..], [0, 0, 0], "and then only asks");

            game.pace(pace);
            let mut without = 0;
            while game.play() && game.added == 0 {
                without += 1;
                assert!(without < 3 + multiplier, "every image has come back by now");
            }
            assert_eq!((game.added, &game.moments), (multiplier - 1, &vec![]), "no frame before it was copied");
            assert!(pace == Pace::PerWait || without == 0);
            // and waits for them again, as before
            game.pace(Pace::PerWait);
            for _ in 0..5 {
                game.play();
                assert_eq!((game.added, game.moments.is_empty()), (multiplier - 1, layers == 2 || copy_mode()));
            }
            assert_eq!(game.end(), [""; 0]);
        }
    }
}

/// That some images come back is no reason to wait for more: with one on the screen and one in the game's hands, there is none for the
/// layer, and each wait would run out.
#[test]
fn images_that_only_the_game_gets_are_waited_for_once() {
    for multiplier in 2..=MAX_MULTIPLIER {
        unsafe {
            let mut game = Game::new(multiplier, 1);
            assert_eq!(game.renew(), OK);
            for _ in 0..3 {
                game.play();
            }
            // the game keeps all but the one it goes on with
            let mut kept: Vec<_> = (0..multiplier + 2).map(|_| game.draw().unwrap()).collect();
            game.present(Ok(kept.pop().unwrap()));
            for _ in 0..20 {
                game.play();
                assert_eq!(game.added, 0);
            }
            let limits = std::mem::take(&mut game.driver.now().ran_out);
            assert_eq!(limits.iter().filter(|limit| **limit > 0).count(), 1, "waits again and again: {limits:?}");
            for drawn in kept {
                game.present(Ok(drawn));
            }
            game.play();
            assert_eq!(game.added, multiplier - 1);
            assert_eq!(game.end(), [""; 0]);
        }
    }
}

/// While one thread stands in the driver because its window is hidden, the others get on.
#[test]
fn a_hidden_window_holds_up_nobody_else() {
    for call in ["vkAcquireNextImageKHR", "vkQueuePresentKHR", "vkCreateSwapchainKHR", "vkGetDeviceQueue"] {
        unsafe {
            let mut hidden = Game::new(2, 1);
            assert_eq!(hidden.renew(), OK);
            let (i, ready) = hidden.draw().unwrap();
            let driver = hidden.driver.clone();
            let presenting = std::thread::spawn(move || {
                hidden.driver.now().hold = Some((std::thread::current().id(), call));
                let r = match call {
                    "vkCreateSwapchainKHR" => {
                        let next = hidden.next_swapchain();
                        hidden.drop_swapchain();
                        next.map(|next| hidden.swapchain = next).err().unwrap_or(OK)
                    }
                    "vkGetDeviceQueue" => {
                        get_device_queue(hidden.driver.device(), 1, 0, &mut hidden.queue);
                        hidden.show(i, &ready)
                    }
                    _ => hidden.show(i, &ready),
                };
                (hidden, r)
            });
            let wait = driver.moved.wait_timeout_while(driver.now(), Duration::from_secs(10), |now| !now.held).unwrap();
            assert!(!wait.1.timed_out(), "the layer never got to {call}");
            drop(wait);
            let (done, steps) = mpsc::channel();
            let other = {
                let driver = driver.clone();
                std::thread::spawn(move || {
                    let name = c"vkAllocateMemory".as_ptr();
                    assert!(get_device_proc_addr(driver.device(), name).is_some());
                    done.send("vkGetDeviceProcAddr").unwrap();
                    // the layer knows no instance here, and has looked for one
                    assert!(get_instance_proc_addr(vk::Instance::from_raw(driver.device().as_raw()), name).is_none());
                    done.send("vkGetInstanceProcAddr").unwrap();
                    let mut window = Game::on(driver, 2, 1);
                    done.send("vkGetDeviceQueue").unwrap();
                    assert_eq!(window.renew(), OK);
                    done.send("vkCreateSwapchainKHR").unwrap();
                    window.play();
                    done.send("vkQueuePresentKHR").unwrap();
                    window.drop_swapchain();
                    done.send("vkDestroySwapchainKHR").unwrap();
                    let mut second = Game::new(2, 1);
                    assert_eq!(second.renew(), OK);
                    assert_eq!(second.end(), [""; 0]);
                    done.send("vkDestroyDevice").unwrap();
                    window
                })
            };
            // a thread that ends hangs up; one that stands still does not
            let mut got = vec![];
            let stuck = loop {
                match steps.recv_timeout(Duration::from_secs(10)) {
                    Ok(step) => got.push(step),
                    Err(e) => break e == mpsc::RecvTimeoutError::Timeout,
                }
            };
            driver.now().hold = None;
            driver.moved.notify_all();
            let (mut hidden, r) = presenting.join().unwrap();
            let window = other.join().unwrap();
            assert!(!stuck, "held up by a window that waits in {call}: everything after {got:?}");
            assert_eq!((r, hidden.stopped), (OK, false));
            hidden.mine.extend(window.mine);
            hidden.faults.extend(window.faults);
            assert_eq!(hidden.end(), [""; 0]);
        }
    }
}

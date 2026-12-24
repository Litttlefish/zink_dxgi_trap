//! Vulkan 侧处理函数：设备与队列记录、WSI 对象、交换链图像和 acquire 边界。

use crate::WINDOW_PROBE;
use crate::dxgi;
use crate::metrics;
use crate::{
    DeviceRecord, INSTANCE, MAX_IMAGE_COUNT, QueueRecord, STATE, SurfaceRecord, SwapchainRecord,
};
use ash::vk::PFN_vkGetPhysicalDeviceProperties;
use ash::vk::PhysicalDeviceProperties;
use ash::vk::{
    self, AllocationCallbacks, ColorSpaceKHR, CompositeAlphaFlagsKHR, Device, DeviceCreateInfo,
    Extent2D, Format, Handle, ImageUsageFlags, Instance, PFN_vkAcquireNextImageKHR,
    PFN_vkCreateDevice, PFN_vkCreateSwapchainKHR, PFN_vkCreateWin32SurfaceKHR, PFN_vkDestroyDevice,
    PFN_vkDestroySurfaceKHR, PFN_vkDestroySwapchainKHR, PFN_vkGetDeviceQueue,
    PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR, PFN_vkGetPhysicalDeviceSurfaceFormatsKHR,
    PFN_vkGetPhysicalDeviceSurfacePresentModesKHR, PFN_vkGetPhysicalDeviceSurfaceSupportKHR,
    PFN_vkGetSwapchainImagesKHR, PFN_vkVoidFunction, PhysicalDevice, PresentModeKHR, Queue,
    Result as VkResult, SurfaceCapabilitiesKHR, SurfaceFormatKHR, SurfaceKHR,
    SurfaceTransformFlagsKHR, SwapchainCreateInfoKHR, SwapchainKHR, Win32SurfaceCreateInfoKHR,
};
use crossbeam_utils::CachePadded;
use log::{debug, error, info, warn};
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::{size_of, transmute_copy};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, OnceLock};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindow};

static CREATE_DEVICE: OnceLock<PFN_vkCreateDevice> = OnceLock::new();
static DESTROY_DEVICE: OnceLock<PFN_vkDestroyDevice> = OnceLock::new();
static DEVICE_QUEUE: OnceLock<PFN_vkGetDeviceQueue> = OnceLock::new();
static DESTROY_SEMAPHORE: OnceLock<vk::PFN_vkDestroySemaphore> = OnceLock::new();
static QUEUE_SUBMIT: OnceLock<vk::PFN_vkQueueSubmit> = OnceLock::new();
static QUEUE_SUBMIT2: OnceLock<vk::PFN_vkQueueSubmit2> = OnceLock::new();

static QUEUE_LOCKS: LazyLock<RwLock<FxHashMap<u64, &'static Mutex<()>>>> =
    LazyLock::new(|| RwLock::new(HashMap::with_hasher(rustc_hash::FxBuildHasher)));

fn queue_lock(queue: Queue) -> &'static Mutex<()> {
    let raw = queue.as_raw();
    if let Some(lock) = QUEUE_LOCKS.read().get(&raw).copied() {
        return lock;
    }
    let mut locks = QUEUE_LOCKS.write();
    *locks
        .entry(raw)
        .or_insert_with(|| Box::leak(Box::new(Mutex::new(()))))
}

pub(crate) const VIRTUAL_ACQUIRE_ENABLED: bool = false;
const VIRTUAL_SEMAPHORE_SLOTS: usize = 8;
static VIRTUAL_ACQUIRE: LazyLock<CachePadded<[AtomicU64; VIRTUAL_SEMAPHORE_SLOTS]>> =
    LazyLock::new(|| CachePadded::from(std::array::from_fn(|_| AtomicU64::default())));

/// Mark an acquire semaphore already available through the CPU waitable.
fn virtual_acquire_mark(semaphore: vk::Semaphore) -> bool {
    let raw = semaphore.as_raw();
    if raw == 0 {
        return false;
    }
    let table = &*VIRTUAL_ACQUIRE;
    if table.iter().any(|slot| slot.load(Ordering::Acquire) == raw) {
        return true;
    }
    for slot in table.iter() {
        if slot
            .compare_exchange(0, raw, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return true;
        }
    }
    false
}

fn virtual_acquire_pending(semaphore: vk::Semaphore) -> bool {
    let raw = semaphore.as_raw();
    raw != 0
        && VIRTUAL_ACQUIRE
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == raw)
}

fn virtual_acquire_take(semaphore: vk::Semaphore) -> bool {
    let raw = semaphore.as_raw();
    if raw == 0 {
        return false;
    }
    for slot in VIRTUAL_ACQUIRE.iter() {
        if slot.load(Ordering::Acquire) == raw {
            return slot
                .compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok();
        }
    }
    false
}

fn virtual_acquire_forget(semaphore: vk::Semaphore) {
    let raw = semaphore.as_raw();
    if raw == 0 {
        return;
    }
    for slot in VIRTUAL_ACQUIRE.iter() {
        let _ = slot.compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

unsafe extern "system" fn zink_destroy_semaphore(
    device: Device,
    semaphore: vk::Semaphore,
    p_allocator: *const AllocationCallbacks<'_>,
) {
    virtual_acquire_forget(semaphore);
    unsafe {
        DESTROY_SEMAPHORE.get().unwrap_unchecked()(device, semaphore, p_allocator);
    }
}

unsafe fn as_vk_void_fn<T: Copy>(function: T) -> PFN_vkVoidFunction {
    assert_eq!(size_of::<T>(), size_of::<PFN_vkVoidFunction>());
    unsafe { transmute_copy(&function) }
}

/// 保存真实入口，并返回对应的包装函数。
unsafe fn install<T: Copy>(
    storage: &OnceLock<T>,
    pfn: PFN_vkVoidFunction,
    wrapper: T,
) -> PFN_vkVoidFunction {
    pfn?;
    assert_eq!(size_of::<T>(), size_of::<PFN_vkVoidFunction>());
    let real: T = unsafe { transmute_copy(&pfn) };
    let _ = storage.set(real);
    unsafe { as_vk_void_fn(wrapper) }
}

fn real_gipa() -> Option<vk::PFN_vkGetInstanceProcAddr> {
    unsafe { super::GIPA }
}

fn real_gdpa() -> Option<vk::PFN_vkGetDeviceProcAddr> {
    unsafe { super::GDPA }
}

unsafe fn instance_function<T: Copy>(instance: Instance, name: &CStr) -> Result<T, String> {
    let gipa = real_gipa().ok_or_else(|| "real GIPA is unavailable".to_owned())?;
    let pfn = unsafe { gipa(instance, name.as_ptr()) }
        .ok_or_else(|| format!("{} is unavailable", name.to_string_lossy()))?;
    assert_eq!(size_of::<T>(), size_of::<PFN_vkVoidFunction>());
    Ok(unsafe { transmute_copy(&pfn) })
}

unsafe fn device_function<T: Copy>(device: Device, name: &CStr) -> Result<T, String> {
    let gdpa = real_gdpa().ok_or_else(|| "real GDPA is unavailable".to_owned())?;
    let pfn = unsafe { gdpa(device, name.as_ptr()) }
        .ok_or_else(|| format!("{} is unavailable", name.to_string_lossy()))?;
    assert_eq!(size_of::<T>(), size_of::<PFN_vkVoidFunction>());
    Ok(unsafe { transmute_copy(&pfn) })
}

struct RelayFns {
    queue_submit: vk::PFN_vkQueueSubmit,
    wait_semaphores: vk::PFN_vkWaitSemaphores,
    queue_wait_idle: vk::PFN_vkQueueWaitIdle,
}

impl RelayFns {
    unsafe fn load(device: Device, _instance: Instance) -> Result<Self, String> {
        unsafe {
            Ok(Self {
                queue_submit: device_function(device, c"vkQueueSubmit")?,
                wait_semaphores: device_function(device, c"vkWaitSemaphores")?,
                queue_wait_idle: device_function(device, c"vkQueueWaitIdle")?,
            })
        }
    }
}

struct Relay {
    device: Device,
    queue: Queue,
    fns: RelayFns,
    private: bool,
    last_timeline: Option<(vk::Semaphore, u64)>,
}

static RELAY: OnceLock<Mutex<Option<Relay>>> = OnceLock::new();
static PRIVATE_RELAY_ACTIVE: AtomicBool = AtomicBool::new(false);

fn refresh_private_relay_active() {
    let active = STATE
        .read()
        .devices
        .values()
        .any(|record| record.relay_queue.is_some());
    PRIVATE_RELAY_ACTIVE.store(active, Ordering::Release);
}

impl Relay {
    unsafe fn new(
        record: DeviceRecord,
        queue_record: QueueRecord,
        private: bool,
    ) -> Result<Self, String> {
        let device = queue_record.device;
        let fns = unsafe { RelayFns::load(device, record.instance)? };
        info!(
            "created Vulkan relay on {} queue family {} queue={:#x}",
            if private { "private" } else { "shared" },
            queue_record.family,
            queue_record.queue.as_raw()
        );
        Ok(Self {
            device,
            queue: queue_record.queue,
            fns,
            private,
            last_timeline: None,
        })
    }

    /// Present 中继：等待应用的二进制 semaphores，然后直接 signal 共享 timeline。
    /// 没有命令缓冲需要录制或提交，D3D12 队列负责等待该 timeline。
    unsafe fn submit_timeline(
        &mut self,
        wait_semaphores: &[vk::Semaphore],
        timeline: vk::Semaphore,
        value: u64,
    ) -> Result<(), String> {
        let wait_count = wait_semaphores.len();
        let inline_stages = [vk::PipelineStageFlags::TOP_OF_PIPE; 8];
        let inline_values = [0u64; 8];
        let wait_stages: Cow<'_, [vk::PipelineStageFlags]> = if wait_count <= inline_stages.len() {
            Cow::Borrowed(&inline_stages[..wait_count])
        } else {
            Cow::Owned(vec![vk::PipelineStageFlags::TOP_OF_PIPE; wait_count])
        };
        let wait_values: Cow<'_, [u64]> = if wait_count <= inline_values.len() {
            Cow::Borrowed(&inline_values[..wait_count])
        } else {
            Cow::Owned(vec![0u64; wait_count])
        };
        let signal_values = [value];
        let signals = [timeline];
        let mut timeline_info = vk::TimelineSemaphoreSubmitInfo {
            wait_semaphore_value_count: wait_values.len() as _,
            p_wait_semaphore_values: wait_values.as_ptr(),
            signal_semaphore_value_count: 1,
            p_signal_semaphore_values: signal_values.as_ptr(),
            ..Default::default()
        };
        let submit = vk::SubmitInfo {
            p_next: &mut timeline_info as *mut _ as _,
            wait_semaphore_count: wait_semaphores.len() as _,
            p_wait_semaphores: wait_semaphores.as_ptr(),
            p_wait_dst_stage_mask: wait_stages.as_ptr(),
            command_buffer_count: 0,
            p_command_buffers: ptr::null(),
            signal_semaphore_count: 1,
            p_signal_semaphores: signals.as_ptr(),
            ..Default::default()
        };

        let result = unsafe { (self.fns.queue_submit)(self.queue, 1, &submit, vk::Fence::null()) };
        if result != VkResult::SUCCESS {
            return Err(format!("vkQueueSubmit(relay) failed: {result:?}"));
        }
        self.last_timeline = Some((timeline, value));
        Ok(())
    }

    /// Acquire 只要求输出 semaphore/fence，不等待任何 GPU semaphore，因此可以用空提交异步发出。
    unsafe fn submit_signal_only(
        &self,
        signal: Option<vk::Semaphore>,
        fence: Option<vk::Fence>,
    ) -> Result<(), String> {
        let signals = [signal.unwrap_or(vk::Semaphore::null())];
        let submit = vk::SubmitInfo {
            signal_semaphore_count: signal.is_some() as _,
            p_signal_semaphores: signals.as_ptr(),
            ..Default::default()
        };
        let result = unsafe {
            (self.fns.queue_submit)(self.queue, 1, &submit, fence.unwrap_or(vk::Fence::null()))
        };
        if result != VkResult::SUCCESS {
            return Err(format!("vkQueueSubmit(acquire relay) failed: {result:?}"));
        }
        Ok(())
    }

    unsafe fn wait_idle(&mut self) {
        if self.private {
            let result = unsafe { (self.fns.queue_wait_idle)(self.queue) };
            if result != VkResult::SUCCESS {
                warn!("vkQueueWaitIdle(relay) failed: {result:?}");
            }
            self.last_timeline = None;
            return;
        }
        let Some((timeline, value)) = self.last_timeline else {
            return;
        };
        let semaphores = [timeline];
        let values = [value];
        let wait_info = vk::SemaphoreWaitInfo {
            semaphore_count: 1,
            p_semaphores: semaphores.as_ptr(),
            p_values: values.as_ptr(),
            ..Default::default()
        };
        let result = unsafe { (self.fns.wait_semaphores)(self.device, &wait_info, u64::MAX) };
        if result != VkResult::SUCCESS {
            warn!("vkWaitSemaphores(relay idle) failed: {result:?}");
            return;
        }
        self.last_timeline = None;
    }
}

fn relay_records() -> Result<(DeviceRecord, QueueRecord, bool), String> {
    let state = STATE.read();
    if let Some((record, queue_record)) = state
        .devices
        .values()
        .find_map(|record| record.relay_queue.map(|relay_queue| (*record, relay_queue)))
    {
        return Ok((record, queue_record, true));
    }
    let queue_record = state
        .queues
        .values()
        .find(|record| record.family == 0)
        .copied()
        .ok_or_else(|| "no graphics queue was recorded for the relay".to_owned())?;
    let record = state
        .devices
        .get(&queue_record.device.as_raw())
        .copied()
        .ok_or_else(|| "the relay queue has no device record".to_owned())?;
    Ok((record, queue_record, false))
}

/// 在 relay 队列上异步 signal acquire semaphore 或 fence。
unsafe fn relay_acquire_signal(
    signal: Option<vk::Semaphore>,
    fence: Option<vk::Fence>,
) -> Result<(), String> {
    if signal.is_none() && fence.is_none() {
        return Ok(());
    }
    if PRIVATE_RELAY_ACTIVE.load(Ordering::Acquire) {
        let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
        if let Some(relay) = relay.as_mut()
            && relay.private
        {
            return unsafe { relay.submit_signal_only(signal, fence) };
        }
    }
    let (record, queue_record, private) = relay_records()?;
    let _queue_guard = if private {
        None
    } else {
        Some(queue_lock(queue_record.queue).lock())
    };
    let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
    if relay.is_none() {
        *relay = Some(unsafe { Relay::new(record, queue_record, private)? });
    }
    unsafe { relay.as_mut().unwrap().submit_signal_only(signal, fence) }
}

/// 异步提交 present 中继；返回时 Vulkan 提交已入队，D3D12 队列还没执行 Wait。
unsafe fn relay_present_timeline(
    wait_semaphores: &[vk::Semaphore],
    timeline: vk::Semaphore,
    value: u64,
) -> Result<(), String> {
    if PRIVATE_RELAY_ACTIVE.load(Ordering::Acquire) {
        let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
        if let Some(relay) = relay.as_mut()
            && relay.private
        {
            return unsafe { relay.submit_timeline(wait_semaphores, timeline, value) };
        }
    }
    let (record, queue_record, private) = relay_records()?;
    let _queue_guard = if private {
        None
    } else {
        Some(queue_lock(queue_record.queue).lock())
    };
    let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
    if relay.is_none() {
        *relay = Some(unsafe { Relay::new(record, queue_record, private)? });
    }
    unsafe {
        relay
            .as_mut()
            .unwrap()
            .submit_timeline(wait_semaphores, timeline, value)
    }
}

/// 释放含 timeline signal 的旧交换链前，等待层里仍在飞的 relay 命令。
pub(crate) unsafe fn relay_wait_idle() {
    let Ok((_record, queue_record, private)) = relay_records() else {
        return;
    };
    let _queue_guard = if private {
        None
    } else {
        Some(queue_lock(queue_record.queue).lock())
    };
    let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
    if let Some(relay) = relay.as_mut() {
        unsafe {
            relay.wait_idle();
        }
    }
}

unsafe fn real_submit_without_virtual_waits(
    queue: Queue,
    submit_count: u32,
    p_submits: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> VkResult {
    let real = unsafe { *QUEUE_SUBMIT.get().unwrap_unchecked() };
    if submit_count == 0 || p_submits.is_null() {
        return unsafe { real(queue, submit_count, p_submits, fence) };
    }
    if !VIRTUAL_ACQUIRE_ENABLED {
        return unsafe { real(queue, submit_count, p_submits, fence) };
    }
    let submits = unsafe { std::slice::from_raw_parts(p_submits, submit_count as usize) };
    let has_virtual_wait = submits.iter().any(|submit| {
        if submit.wait_semaphore_count == 0 || submit.p_wait_semaphores.is_null() {
            return false;
        }
        let waits = unsafe {
            std::slice::from_raw_parts(
                submit.p_wait_semaphores,
                submit.wait_semaphore_count as usize,
            )
        };
        waits
            .iter()
            .any(|semaphore| virtual_acquire_pending(*semaphore))
    });
    if !has_virtual_wait {
        return unsafe { real(queue, submit_count, p_submits, fence) };
    }

    const INLINE_SUBMIT_COUNT: usize = 4;
    const INLINE_WAIT_COUNT: usize = 8;
    let submit_count_usize = submit_count as usize;
    if submit_count_usize <= INLINE_SUBMIT_COUNT
        && submits.iter().all(|submit| {
            submit.p_wait_semaphores.is_null()
                || submit.wait_semaphore_count as usize <= INLINE_WAIT_COUNT
        })
    {
        let mut filtered = [vk::SubmitInfo::default(); INLINE_SUBMIT_COUNT];
        let mut semaphores = [[vk::Semaphore::null(); INLINE_WAIT_COUNT]; INLINE_SUBMIT_COUNT];
        let mut stages =
            [[vk::PipelineStageFlags::empty(); INLINE_WAIT_COUNT]; INLINE_SUBMIT_COUNT];

        for (index, original) in submits.iter().enumerate() {
            let wait_count = if original.p_wait_semaphores.is_null() {
                0
            } else {
                original.wait_semaphore_count as usize
            };
            let mut kept = 0;
            for wait_index in 0..wait_count {
                let semaphore = unsafe { *original.p_wait_semaphores.add(wait_index) };
                if virtual_acquire_take(semaphore) {
                    continue;
                }
                let stage = if original.p_wait_dst_stage_mask.is_null() {
                    vk::PipelineStageFlags::ALL_COMMANDS
                } else {
                    unsafe { *original.p_wait_dst_stage_mask.add(wait_index) }
                };
                semaphores[index][kept] = semaphore;
                stages[index][kept] = stage;
                kept += 1;
            }
            let mut submit = *original;
            submit.wait_semaphore_count = kept as u32;
            submit.p_wait_semaphores = if kept == 0 {
                ptr::null()
            } else {
                semaphores[index].as_ptr()
            };
            submit.p_wait_dst_stage_mask = if kept == 0 {
                ptr::null()
            } else {
                stages[index].as_ptr()
            };
            filtered[index] = submit;
        }
        return unsafe { real(queue, submit_count, filtered.as_ptr(), fence) };
    }

    let mut semaphore_storage: Vec<Vec<vk::Semaphore>> = Vec::with_capacity(submits.len());
    let mut stage_storage: Vec<Vec<vk::PipelineStageFlags>> = Vec::with_capacity(submits.len());
    for submit in submits {
        let count = submit.wait_semaphore_count as usize;
        let waits = if count == 0 || submit.p_wait_semaphores.is_null() {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(submit.p_wait_semaphores, count) }
        };
        let owned_stages;
        let stages = if waits.is_empty() {
            &[][..]
        } else if submit.p_wait_dst_stage_mask.is_null() {
            owned_stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; waits.len()];
            &owned_stages[..]
        } else {
            unsafe { std::slice::from_raw_parts(submit.p_wait_dst_stage_mask, waits.len()) }
        };

        let mut kept_semaphores = Vec::with_capacity(waits.len());
        let mut kept_stages = Vec::with_capacity(waits.len());
        for (semaphore, stage) in waits.iter().copied().zip(stages.iter().copied()) {
            if virtual_acquire_pending(semaphore) && virtual_acquire_take(semaphore) {
                continue;
            }
            kept_semaphores.push(semaphore);
            kept_stages.push(stage);
        }
        semaphore_storage.push(kept_semaphores);
        stage_storage.push(kept_stages);
    }

    let mut filtered = Vec::with_capacity(submits.len());
    for (index, original) in submits.iter().enumerate() {
        let mut submit = *original;
        submit.wait_semaphore_count = semaphore_storage[index].len() as u32;
        submit.p_wait_semaphores = if semaphore_storage[index].is_empty() {
            ptr::null()
        } else {
            semaphore_storage[index].as_ptr()
        };
        submit.p_wait_dst_stage_mask = if stage_storage[index].is_empty() {
            ptr::null()
        } else {
            stage_storage[index].as_ptr()
        };
        filtered.push(submit);
    }
    unsafe { real(queue, submit_count, filtered.as_ptr(), fence) }
}

unsafe extern "system" fn zink_queue_submit(
    queue: Queue,
    submit_count: u32,
    p_submits: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> VkResult {
    if PRIVATE_RELAY_ACTIVE.load(Ordering::Acquire) {
        return unsafe { real_submit_without_virtual_waits(queue, submit_count, p_submits, fence) };
    }
    let lock = queue_lock(queue);
    let _guard = lock.lock();
    unsafe { real_submit_without_virtual_waits(queue, submit_count, p_submits, fence) }
}

unsafe extern "system" fn zink_queue_submit2(
    queue: Queue,
    submit_count: u32,
    p_submits: *const vk::SubmitInfo2<'_>,
    fence: vk::Fence,
) -> VkResult {
    if PRIVATE_RELAY_ACTIVE.load(Ordering::Acquire) {
        unsafe { QUEUE_SUBMIT2.get().unwrap_unchecked()(queue, submit_count, p_submits, fence) }
    } else {
        let lock = queue_lock(queue);
        let _guard = lock.lock();
        unsafe { QUEUE_SUBMIT2.get().unwrap_unchecked()(queue, submit_count, p_submits, fence) }
    }
}

#[derive(Clone, Copy)]
struct RelayQueuePlan {
    family: u32,
    index: u32,
    priority: f32,
    existing_entry: Option<usize>,
}

fn query_queue_families(
    instance: Instance,
    physical_device: PhysicalDevice,
) -> Result<Vec<vk::QueueFamilyProperties>, String> {
    let get_properties: vk::PFN_vkGetPhysicalDeviceQueueFamilyProperties =
        unsafe { instance_function(instance, c"vkGetPhysicalDeviceQueueFamilyProperties")? };
    let mut count = 0u32;
    unsafe { get_properties(physical_device, &mut count, ptr::null_mut()) };
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut properties = vec![vk::QueueFamilyProperties::default(); count as usize];
    unsafe { get_properties(physical_device, &mut count, properties.as_mut_ptr()) };
    properties.truncate(count as usize);
    Ok(properties)
}

fn select_relay_queue_plan(
    properties: &[vk::QueueFamilyProperties],
    queue_infos: &[vk::DeviceQueueCreateInfo<'_>],
) -> Option<RelayQueuePlan> {
    let mut requested = vec![0u32; properties.len()];
    for info in queue_infos {
        if let Some(count) = requested.get_mut(info.queue_family_index as usize) {
            *count = count.saturating_add(info.queue_count);
        }
    }

    let candidate = |family: usize| -> Option<RelayQueuePlan> {
        let properties = properties.get(family)?;
        let requested_count = requested.get(family).copied().unwrap_or(0);
        if requested_count >= properties.queue_count {
            return None;
        }
        let existing_entry = queue_infos
            .iter()
            .position(|info| info.queue_family_index as usize == family);
        let priority = existing_entry
            .and_then(|index| {
                let info = &queue_infos[index];
                if info.queue_count > 0 && !info.p_queue_priorities.is_null() {
                    Some(unsafe { *info.p_queue_priorities })
                } else {
                    None
                }
            })
            .unwrap_or(0.0);
        Some(RelayQueuePlan {
            family: family as u32,
            index: requested_count,
            priority,
            existing_entry,
        })
    };

    if let Some(plan) = candidate(0) {
        return Some(plan);
    }

    let queue_flags = vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE | vk::QueueFlags::TRANSFER;
    for family in 1..properties.len() {
        if requested[family] == 0 || !properties[family].queue_flags.intersects(queue_flags) {
            continue;
        }
        if let Some(plan) = candidate(family) {
            return Some(plan);
        }
    }
    for family in 1..properties.len() {
        if requested[family] != 0 || !properties[family].queue_flags.intersects(queue_flags) {
            continue;
        }
        if let Some(plan) = candidate(family) {
            return Some(plan);
        }
    }
    None
}

unsafe extern "system" fn zink_create(
    physical_device: PhysicalDevice,
    p_create_info: *const DeviceCreateInfo<'_>,
    p_allocator: *const AllocationCallbacks<'_>,
    p_device: *mut Device,
) -> VkResult {
    let original_create_info = if p_create_info.is_null() {
        None
    } else {
        Some(unsafe { &*p_create_info })
    };
    let instance = INSTANCE.get().copied().unwrap_or(Instance::null());
    let mut owned_priorities: Vec<Vec<f32>> = Vec::new();
    let mut queue_infos: Vec<vk::DeviceQueueCreateInfo<'_>> = Vec::new();
    let mut modified_create_info: Option<vk::DeviceCreateInfo<'_>> = None;
    let mut relay_plan: Option<RelayQueuePlan> = None;

    if let Some(original) = original_create_info
        && instance != Instance::null()
    {
        match query_queue_families(instance, physical_device) {
            Ok(properties) => {
                let infos: &[vk::DeviceQueueCreateInfo<'_>] = if original.queue_create_info_count
                    > 0
                    && !original.p_queue_create_infos.is_null()
                {
                    unsafe {
                        std::slice::from_raw_parts(
                            original.p_queue_create_infos,
                            original.queue_create_info_count as usize,
                        )
                    }
                } else {
                    &[]
                };
                if let Some(selected) = select_relay_queue_plan(&properties, infos) {
                    queue_infos.extend_from_slice(infos);
                    if let Some(entry_index) = selected.existing_entry {
                        let original_info = infos[entry_index];
                        let mut priorities = if original_info.queue_count > 0
                            && !original_info.p_queue_priorities.is_null()
                        {
                            unsafe {
                                std::slice::from_raw_parts(
                                    original_info.p_queue_priorities,
                                    original_info.queue_count as usize,
                                )
                            }
                            .to_vec()
                        } else {
                            Vec::new()
                        };
                        priorities.push(selected.priority);
                        owned_priorities.push(priorities);
                        let pointer = owned_priorities.last().unwrap().as_ptr();
                        let info = &mut queue_infos[entry_index];
                        info.queue_count = info.queue_count.saturating_add(1);
                        info.p_queue_priorities = pointer;
                    } else {
                        owned_priorities.push(vec![selected.priority]);
                        let pointer = owned_priorities.last().unwrap().as_ptr();
                        let mut info = vk::DeviceQueueCreateInfo::default();
                        info.queue_family_index = selected.family;
                        info.queue_count = 1;
                        info.p_queue_priorities = pointer;
                        queue_infos.push(info);
                    }
                    let mut modified = *original;
                    modified.queue_create_info_count = queue_infos.len() as u32;
                    modified.p_queue_create_infos = queue_infos.as_ptr();
                    modified_create_info = Some(modified);
                    relay_plan = Some(selected);
                    info!(
                        "vkCreateDevice: requesting private relay queue family={} index={} priority={}",
                        selected.family, selected.index, selected.priority
                    );
                } else {
                    info!(
                        "vkCreateDevice: no spare queue family for private relay queue; falling back to shared graphics queue"
                    );
                }
            }
            Err(error) => warn!(
                "vkCreateDevice: queue family query failed: {error}; falling back to shared graphics queue"
            ),
        }
    }

    let call_create = |create_info: *const DeviceCreateInfo<'_>| unsafe {
        CREATE_DEVICE.get().unwrap_unchecked()(physical_device, create_info, p_allocator, p_device)
    };
    let mut result = if let Some(modified) = modified_create_info.as_ref() {
        call_create(modified as *const _)
    } else {
        call_create(p_create_info)
    };
    let mut private_queue_created = result.result().is_ok() && relay_plan.is_some();
    if result.result().is_err() && relay_plan.is_some() {
        warn!(
            "vkCreateDevice with private relay queue failed: {result:?}; retrying with original device create info"
        );
        result = call_create(p_create_info);
        private_queue_created = false;
    }

    if result.result().is_ok() {
        let device = unsafe { *p_device };
        let mut relay_queue = None;
        if private_queue_created {
            let plan = relay_plan.unwrap();
            match unsafe {
                instance_function::<vk::PFN_vkGetDeviceQueue>(instance, c"vkGetDeviceQueue")
            } {
                Ok(get_queue) => {
                    let mut queue = Queue::null();
                    unsafe { get_queue(device, plan.family, plan.index, &mut queue) };
                    if queue != Queue::null() {
                        relay_queue = Some(QueueRecord {
                            device,
                            queue,
                            family: plan.family,
                        });
                        info!(
                            "vkCreateDevice: private relay queue family={} index={} queue={:#x}",
                            plan.family,
                            plan.index,
                            queue.as_raw()
                        );
                    } else {
                        warn!(
                            "vkGetDeviceQueue returned a null private relay queue; falling back to shared graphics queue"
                        );
                    }
                }
                Err(error) => warn!(
                    "vkGetDeviceQueue unavailable for private relay queue: {error}; falling back to shared graphics queue"
                ),
            }
        }
        if relay_queue.is_none() {
            info!("vkCreateDevice: relay queue fallback: shared graphics queue");
        }
        info!(
            "vkCreateDevice physical_device={:#x}, device={:#x}",
            physical_device.as_raw(),
            device.as_raw()
        );
        let record = DeviceRecord {
            physical_device,
            instance,
            relay_queue,
        };
        STATE.write().devices.insert(device.as_raw(), record);
        refresh_private_relay_active();
    } else {
        warn!("vkCreateDevice failed: {result:?}");
    }
    result
}

unsafe extern "system" fn zink_destroy(
    device: Device,
    p_allocator: *const AllocationCallbacks<'_>,
) {
    info!("vkDestroyDevice device={:#x}", device.as_raw());
    {
        let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
        if relay.as_ref().is_some_and(|relay| relay.device == device)
            && let Some(mut relay) = relay.take()
        {
            unsafe {
                relay.wait_idle();
            }
        }
    }
    {
        let mut state = STATE.write();
        let _ = state.devices.remove(&device.as_raw());
        state.queues.retain(|_, record| record.device != device);
    }
    refresh_private_relay_active();
    unsafe {
        DESTROY_DEVICE.get().unwrap_unchecked()(device, p_allocator);
    }
}

unsafe extern "system" fn zink_get_queue(
    device: Device,
    queue_family_index: u32,
    queue_index: u32,
    p_queue: *mut Queue,
) {
    unsafe {
        DEVICE_QUEUE.get().unwrap_unchecked()(device, queue_family_index, queue_index, p_queue)
    };
    if p_queue.is_null() {
        return;
    }
    let queue = unsafe { *p_queue };
    if queue == Queue::null() {
        return;
    }
    info!(
        "vkGetDeviceQueue device={:#x}, family={queue_family_index}, index={queue_index}, queue={:#x}",
        device.as_raw(),
        queue.as_raw()
    );
    STATE.write().queues.insert(
        queue.as_raw(),
        QueueRecord {
            device,
            queue,
            family: queue_family_index,
        },
    );
}

unsafe extern "system" fn create_surface(
    instance: Instance,
    p_create_info: *const Win32SurfaceCreateInfoKHR<'_>,
    _p_allocator: *const AllocationCallbacks<'_>,
    p_surface: *mut SurfaceKHR,
) -> VkResult {
    if p_create_info.is_null() || p_surface.is_null() || instance == Instance::null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let info = unsafe { &*p_create_info };
    if info.hwnd == 0 {
        warn!("vkCreateWin32SurfaceKHR: null HWND");
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let hwnd = HWND(info.hwnd as *mut core::ffi::c_void);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        warn!("vkCreateWin32SurfaceKHR: HWND is not a live window");
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let record = {
        let mut state = STATE.write();
        let id = state.next_handle();
        state.surfaces.insert(
            id,
            SurfaceRecord {
                hwnd,
                physical_devices: Vec::new(),
            },
        );
        id
    };
    unsafe {
        *p_surface = SurfaceKHR::from_raw(record);
    }
    info!(
        "fake vkCreateWin32SurfaceKHR instance={:#x} hwnd={:#x} surface={record:#x}",
        instance.as_raw(),
        info.hwnd
    );
    VkResult::SUCCESS
}

unsafe extern "system" fn destroy_surface(
    _instance: Instance,
    surface: SurfaceKHR,
    _p_allocator: *const AllocationCallbacks<'_>,
) {
    if surface == SurfaceKHR::null() {
        return;
    }
    let id = surface.as_raw();
    let mut state = STATE.write();
    if state.swapchains.values().any(|chain| chain.surface == id) {
        warn!("vkDestroySurfaceKHR surface={id:#x}: still used by a swapchain");
        return;
    }
    if state.surfaces.remove(&id).is_some() {
        info!("vkDestroySurfaceKHR surface={id:#x}");
    } else {
        warn!("vkDestroySurfaceKHR: unknown surface={id:#x}");
    }
}

unsafe extern "system" fn surface_support(
    physical_device: PhysicalDevice,
    queue_family_index: u32,
    surface: SurfaceKHR,
    p_supported: *mut u32,
) -> VkResult {
    if p_supported.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let mut state = STATE.write();
    let Some(record) = state.surfaces.get_mut(&surface.as_raw()) else {
        return VkResult::ERROR_SURFACE_LOST_KHR;
    };
    if !record.physical_devices.contains(&physical_device) {
        record.physical_devices.push(physical_device);
    }
    drop(state);
    unsafe {
        *p_supported = 1;
    }
    info!(
        "vkGetPhysicalDeviceSurfaceSupportKHR physical_device={:#x} family={queue_family_index} surface={:#x} supported=TRUE",
        physical_device.as_raw(),
        surface.as_raw()
    );
    VkResult::SUCCESS
}

unsafe extern "system" fn surface_capabilities(
    physical_device: PhysicalDevice,
    surface: SurfaceKHR,
    p_capabilities: *mut SurfaceCapabilitiesKHR,
) -> VkResult {
    if p_capabilities.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let hwnd = {
        let state = STATE.read();
        match state.surfaces.get(&surface.as_raw()) {
            Some(record) => record.hwnd,
            None => return VkResult::ERROR_SURFACE_LOST_KHR,
        }
    };
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return VkResult::ERROR_SURFACE_LOST_KHR;
    }
    let mut rect = windows::Win32::Foundation::RECT::default();
    if let Err(error) = unsafe { GetClientRect(hwnd, &mut rect) } {
        warn!("GetClientRect failed: {error:?}");
        return VkResult::ERROR_SURFACE_LOST_KHR;
    }
    let width = (rect.right - rect.left).max(0) as u32;
    let height = (rect.bottom - rect.top).max(0) as u32;
    if width == 0 || height == 0 {
        return VkResult::ERROR_OUT_OF_DATE_KHR;
    }
    let extent = WINDOW_PROBE
        .get()
        .and_then(|p| p.dimension)
        .unwrap_or(Extent2D { width, height });
    let mut properties = PhysicalDeviceProperties::default();
    unsafe {
        instance_function::<PFN_vkGetPhysicalDeviceProperties>(
            *INSTANCE.get().unwrap_unchecked(),
            c"vkGetPhysicalDeviceProperties",
        )
        .unwrap_unchecked()(physical_device, &mut properties)
    };
    let max_extent = properties.limits.max_image_dimension2_d;
    unsafe {
        *p_capabilities = SurfaceCapabilitiesKHR {
            min_image_count: crate::configured_min_image_count(),
            max_image_count: MAX_IMAGE_COUNT,
            current_extent: extent,
            min_image_extent: Extent2D {
                width: 1,
                height: 1,
            },
            max_image_extent: Extent2D {
                width: max_extent,
                height: max_extent,
            },
            max_image_array_layers: 1,
            supported_transforms: SurfaceTransformFlagsKHR::IDENTITY,
            current_transform: SurfaceTransformFlagsKHR::IDENTITY,
            supported_composite_alpha: CompositeAlphaFlagsKHR::OPAQUE,
            supported_usage_flags: ImageUsageFlags::COLOR_ATTACHMENT
                | ImageUsageFlags::TRANSFER_SRC
                | ImageUsageFlags::TRANSFER_DST
                | ImageUsageFlags::SAMPLED,
        };
    }
    info!(
        "vkGetPhysicalDeviceSurfaceCapabilitiesKHR surface={:#x} extent={}x{}",
        surface.as_raw(),
        width,
        height
    );
    VkResult::SUCCESS
}

unsafe extern "system" fn surface_formats(
    _physical_device: PhysicalDevice,
    _surface: SurfaceKHR,
    p_count: *mut u32,
    p_formats: *mut SurfaceFormatKHR,
) -> VkResult {
    if p_count.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let available = [
        SurfaceFormatKHR {
            format: Format::B8G8R8A8_UNORM,
            color_space: ColorSpaceKHR::SRGB_NONLINEAR,
        },
        SurfaceFormatKHR {
            format: Format::A2B10G10R10_UNORM_PACK32,
            color_space: ColorSpaceKHR::SRGB_NONLINEAR,
        },
        SurfaceFormatKHR {
            format: Format::R16G16B16A16_SFLOAT,
            color_space: ColorSpaceKHR::SRGB_NONLINEAR,
        },
    ];
    let capacity = unsafe { *p_count } as usize;
    unsafe {
        *p_count = available.len() as u32;
    }
    if p_formats.is_null() {
        return VkResult::SUCCESS;
    }
    let copied = capacity.min(available.len());
    if copied > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(available.as_ptr(), p_formats, copied);
        }
    }
    if capacity < available.len() {
        VkResult::INCOMPLETE
    } else {
        VkResult::SUCCESS
    }
}

unsafe extern "system" fn surface_present_modes(
    _physical_device: PhysicalDevice,
    surface: SurfaceKHR,
    p_count: *mut u32,
    p_modes: *mut PresentModeKHR,
) -> VkResult {
    if p_count.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let available = [PresentModeKHR::FIFO, PresentModeKHR::IMMEDIATE];
    let count = if dxgi::tearing_supported() { 2 } else { 1 };
    let available = &available[..count];
    debug!(
        "vkGetPhysicalDeviceSurfacePresentModesKHR surface={:#x} modes={available:?}",
        surface.as_raw()
    );
    let capacity = unsafe { *p_count } as usize;
    unsafe {
        *p_count = available.len() as u32;
    }
    if p_modes.is_null() {
        return VkResult::SUCCESS;
    }
    let copied = capacity.min(available.len());
    if copied > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(available.as_ptr(), p_modes, copied);
        }
    }
    if capacity < available.len() {
        VkResult::INCOMPLETE
    } else {
        VkResult::SUCCESS
    }
}

unsafe extern "system" fn create_swapchain(
    device: Device,
    p_create_info: *const SwapchainCreateInfoKHR<'_>,
    _p_allocator: *const AllocationCallbacks<'_>,
    p_swapchain: *mut SwapchainKHR,
) -> VkResult {
    if p_create_info.is_null() || p_swapchain.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let info = unsafe { &*p_create_info };
    info!(
        "vkCreateSwapchainKHR surface={:#x} count={} format={:?} color_space={:?} extent={}x{} usage={:?} present_mode={:?} old={:#x}",
        info.surface.as_raw(),
        info.min_image_count,
        info.image_format,
        info.image_color_space,
        info.image_extent.width,
        info.image_extent.height,
        info.image_usage,
        info.present_mode,
        info.old_swapchain.as_raw(),
    );

    let image_count = info
        .min_image_count
        .max(crate::configured_min_image_count());
    if !(2..=MAX_IMAGE_COUNT).contains(&image_count) {
        warn!(
            "vkCreateSwapchainKHR: image count {} is outside the supported range",
            image_count
        );
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    if info.image_usage.contains(ImageUsageFlags::STORAGE) {
        warn!("vkCreateSwapchainKHR: STORAGE is not supported by the direct DXGI path");
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let old_handle = info.old_swapchain.as_raw();
    if old_handle != 0 {
        let should_retire = {
            let state = STATE.read();
            match state.swapchains.get(&old_handle) {
                Some(old) if old.device == device && old.surface == info.surface.as_raw() => true,
                Some(_) => {
                    warn!(
                        "vkCreateSwapchainKHR: oldSwapchain belongs to another device or surface"
                    );
                    return VkResult::ERROR_INITIALIZATION_FAILED;
                }
                None if state.retired_swapchains.contains(&old_handle) => false,
                None => {
                    warn!("vkCreateSwapchainKHR: oldSwapchain={old_handle:#x} is unknown");
                    return VkResult::ERROR_INITIALIZATION_FAILED;
                }
            }
        };
        if should_retire {
            // The serial path has no pending GPU work. Tear down the old DXGI
            // swapchain before creating the replacement on the same HWND.
            unsafe {
                relay_wait_idle();
            }
            dxgi::destroy_swapchain(old_handle);
            let mut state = STATE.write();
            if state.swapchains.remove(&old_handle).is_some() {
                state.retired_swapchains.insert(old_handle);
                info!("vkCreateSwapchainKHR retiring old swapchain={old_handle:#x}");
            }
        }
    }

    let hwnd = {
        let state = STATE.read();
        let Some(surface) = state.surfaces.get(&info.surface.as_raw()) else {
            return VkResult::ERROR_SURFACE_LOST_KHR;
        };
        surface.hwnd
    };
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return VkResult::ERROR_SURFACE_LOST_KHR;
    }

    let handle = STATE.write().next_handle();
    let images = match dxgi::create_swapchain(
        handle,
        device,
        hwnd,
        image_count,
        info.image_extent.width,
        info.image_extent.height,
        info.image_format,
        info.image_usage,
        info.present_mode,
    ) {
        Ok(images) => images,
        Err(error) => {
            error!("DXGI swapchain creation failed: {error}");
            return VkResult::ERROR_INITIALIZATION_FAILED;
        }
    };

    STATE.write().swapchains.insert(
        handle,
        SwapchainRecord {
            device,
            surface: info.surface.as_raw(),
            images: images.clone(),
        },
    );
    unsafe {
        *p_swapchain = SwapchainKHR::from_raw(handle);
    }
    info!(
        "vkCreateSwapchainKHR created swapchain={handle:#x} with {} imported images",
        images.len()
    );
    VkResult::SUCCESS
}

unsafe extern "system" fn destroy_swapchain(
    _device: Device,
    swapchain: SwapchainKHR,
    _p_allocator: *const AllocationCallbacks<'_>,
) {
    if swapchain == SwapchainKHR::null() {
        return;
    }
    let id = swapchain.as_raw();
    let (active, retired) = {
        let mut state = STATE.write();
        (
            state.swapchains.remove(&id).is_some(),
            state.retired_swapchains.remove(&id),
        )
    };
    if active {
        unsafe {
            relay_wait_idle();
        }
        dxgi::destroy_swapchain(id);
        info!("vkDestroySwapchainKHR swapchain={id:#x}");
    } else if retired {
        info!("vkDestroySwapchainKHR retired swapchain={id:#x}");
    } else {
        dxgi::destroy_swapchain(id);
        warn!("vkDestroySwapchainKHR: unknown swapchain={id:#x}");
    }
}

unsafe extern "system" fn get_swapchain_images(
    _device: Device,
    swapchain: SwapchainKHR,
    p_count: *mut u32,
    p_images: *mut ash::vk::Image,
) -> VkResult {
    if p_count.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let images = {
        let state = STATE.read();
        match state.swapchains.get(&swapchain.as_raw()) {
            Some(chain) => chain.images.clone(),
            None => return VkResult::ERROR_INITIALIZATION_FAILED,
        }
    };
    let capacity = unsafe { *p_count } as usize;
    unsafe {
        *p_count = images.len() as u32;
    }
    if p_images.is_null() {
        info!(
            "vkGetSwapchainImagesKHR swapchain={:#x} count={}",
            swapchain.as_raw(),
            images.len()
        );
        return VkResult::SUCCESS;
    }
    let copied = capacity.min(images.len());
    if copied > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(images.as_ptr(), p_images, copied);
        }
    }
    if capacity < images.len() {
        VkResult::INCOMPLETE
    } else {
        VkResult::SUCCESS
    }
}

unsafe extern "system" fn acquire_next_image(
    _device: Device,
    swapchain: SwapchainKHR,
    timeout: u64,
    semaphore: ash::vk::Semaphore,
    fence: ash::vk::Fence,
    p_image_index: *mut u32,
) -> VkResult {
    if p_image_index.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }

    let handle = swapchain.as_raw();
    let backend = match dxgi::backend_for(handle) {
        Some(backend) => backend,
        None => {
            return if STATE.read().retired_swapchains.contains(&handle) {
                VkResult::ERROR_OUT_OF_DATE_KHR
            } else {
                VkResult::ERROR_INITIALIZATION_FAILED
            };
        }
    };

    if backend.acquired.load(Ordering::Acquire) != u32::MAX {
        warn!("vkAcquireNextImageKHR swapchain={handle:#x}: another image is still acquired");
        return VkResult::ERROR_OUT_OF_DATE_KHR;
    }

    let image_index = match dxgi::wait_for_available(&backend, timeout) {
        Ok(index) => index,
        Err(result) => {
            info!(
                "vkAcquireNextImageKHR swapchain={handle:#x} timeout={timeout} result={result:?}"
            );
            return result;
        }
    };

    let signal = (semaphore != vk::Semaphore::null()).then_some(semaphore);
    let app_fence = (fence != vk::Fence::null()).then_some(fence);
    let signal_started = metrics::start();
    let virtual_acquire =
        VIRTUAL_ACQUIRE_ENABLED && app_fence.is_none() && signal.is_some_and(virtual_acquire_mark);
    let signal_result = if virtual_acquire {
        Ok(())
    } else {
        unsafe { relay_acquire_signal(signal, app_fence) }
    };
    metrics::add_acquire_signal(signal_started);
    if let Err(error) = signal_result {
        error!("vkAcquireNextImageKHR relay failed: {error}");
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }

    backend.acquired.store(image_index, Ordering::Release);
    unsafe {
        *p_image_index = image_index;
    }
    debug!(
        "vkAcquireNextImageKHR swapchain={handle:#x} image={image_index} semaphore={:#x} fence={:#x}",
        semaphore.as_raw(),
        fence.as_raw()
    );
    VkResult::SUCCESS
}

unsafe extern "system" fn queue_present(
    _queue: Queue,
    p_present_info: *const vk::PresentInfoKHR<'_>,
) -> VkResult {
    if p_present_info.is_null() {
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    let info = unsafe { &*p_present_info };
    if info.swapchain_count != 1 || info.p_swapchains.is_null() || info.p_image_indices.is_null() {
        warn!(
            "vkQueuePresentKHR: only one swapchain per call is supported (count={})",
            info.swapchain_count
        );
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }

    let swapchain = unsafe { *info.p_swapchains }.as_raw();
    let image_index = unsafe { *info.p_image_indices };
    let backend = match dxgi::backend_for(swapchain) {
        Some(backend) => backend,
        None => {
            return if STATE.read().retired_swapchains.contains(&swapchain) {
                VkResult::ERROR_OUT_OF_DATE_KHR
            } else {
                VkResult::ERROR_INITIALIZATION_FAILED
            };
        }
    };

    let acquired = backend.acquired.load(Ordering::Acquire);
    if acquired != image_index {
        warn!(
            "vkQueuePresentKHR swapchain={swapchain:#x} image={image_index}: \
             not the acquired image ({acquired})"
        );
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }

    let wait_semaphores: &[vk::Semaphore] = if info.wait_semaphore_count == 0 {
        &[]
    } else {
        if info.p_wait_semaphores.is_null() {
            return VkResult::ERROR_INITIALIZATION_FAILED;
        }
        unsafe {
            std::slice::from_raw_parts(info.p_wait_semaphores, info.wait_semaphore_count as usize)
        }
    };

    let (ready_semaphore, ready_value) = dxgi::next_ready_signal(&backend);

    let relay_started = metrics::start();
    let relay_result =
        unsafe { relay_present_timeline(wait_semaphores, ready_semaphore, ready_value) };
    metrics::add_present_relay(relay_started);
    if let Err(error) = relay_result {
        error!("vkQueuePresentKHR relay failed: {error}");
        if !info.p_results.is_null() {
            unsafe { *info.p_results = VkResult::ERROR_INITIALIZATION_FAILED };
        }
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }

    if let Err(error) = dxgi::present(&backend, image_index, ready_value) {
        error!("vkQueuePresentKHR: {error}");
        if !info.p_results.is_null() {
            unsafe { *info.p_results = VkResult::ERROR_INITIALIZATION_FAILED };
        }
        backend.acquired.store(u32::MAX, Ordering::Release);
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }

    backend.acquired.store(u32::MAX, Ordering::Release);

    if !info.p_results.is_null() {
        unsafe { *info.p_results = VkResult::SUCCESS };
    }
    metrics::on_present();
    VkResult::SUCCESS
}

pub(crate) unsafe fn wrap_instance(
    name: &str,
    pfn: PFN_vkVoidFunction,
) -> Option<PFN_vkVoidFunction> {
    let wrapper: PFN_vkVoidFunction = match name {
        "vkCreateDevice" => unsafe {
            install(&CREATE_DEVICE, pfn, zink_create as PFN_vkCreateDevice)
        },
        "vkDestroyDevice" => unsafe {
            install(&DESTROY_DEVICE, pfn, zink_destroy as PFN_vkDestroyDevice)
        },
        "vkGetDeviceQueue" => unsafe {
            install(&DEVICE_QUEUE, pfn, zink_get_queue as PFN_vkGetDeviceQueue)
        },
        "vkQueueSubmit" => unsafe {
            install(
                &QUEUE_SUBMIT,
                pfn,
                zink_queue_submit as vk::PFN_vkQueueSubmit,
            )
        },
        "vkQueueSubmit2" => unsafe {
            install(
                &QUEUE_SUBMIT2,
                pfn,
                zink_queue_submit2 as vk::PFN_vkQueueSubmit2,
            )
        },
        "vkDestroySemaphore" => unsafe {
            install(
                &DESTROY_SEMAPHORE,
                pfn,
                zink_destroy_semaphore as vk::PFN_vkDestroySemaphore,
            )
        },
        "vkCreateWin32SurfaceKHR" => unsafe {
            as_vk_void_fn(create_surface as PFN_vkCreateWin32SurfaceKHR)
        },
        "vkDestroySurfaceKHR" => unsafe {
            as_vk_void_fn(destroy_surface as PFN_vkDestroySurfaceKHR)
        },
        "vkGetPhysicalDeviceSurfaceSupportKHR" => unsafe {
            as_vk_void_fn(surface_support as PFN_vkGetPhysicalDeviceSurfaceSupportKHR)
        },
        "vkGetPhysicalDeviceSurfaceCapabilitiesKHR" => unsafe {
            as_vk_void_fn(surface_capabilities as PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR)
        },
        "vkGetPhysicalDeviceSurfaceFormatsKHR" => unsafe {
            as_vk_void_fn(surface_formats as PFN_vkGetPhysicalDeviceSurfaceFormatsKHR)
        },
        "vkGetPhysicalDeviceSurfacePresentModesKHR" => unsafe {
            as_vk_void_fn(surface_present_modes as PFN_vkGetPhysicalDeviceSurfacePresentModesKHR)
        },
        "vkCreateSwapchainKHR" => unsafe {
            as_vk_void_fn(create_swapchain as PFN_vkCreateSwapchainKHR)
        },
        "vkDestroySwapchainKHR" => unsafe {
            as_vk_void_fn(destroy_swapchain as PFN_vkDestroySwapchainKHR)
        },
        "vkGetSwapchainImagesKHR" => unsafe {
            as_vk_void_fn(get_swapchain_images as PFN_vkGetSwapchainImagesKHR)
        },
        "vkAcquireNextImageKHR" => unsafe {
            as_vk_void_fn(acquire_next_image as PFN_vkAcquireNextImageKHR)
        },
        "vkQueuePresentKHR" => unsafe { as_vk_void_fn(queue_present as vk::PFN_vkQueuePresentKHR) },
        _ => return None,
    };
    Some(wrapper)
}

pub(crate) unsafe fn wrap_device(
    name: &str,
    pfn: PFN_vkVoidFunction,
) -> Option<PFN_vkVoidFunction> {
    let wrapper: PFN_vkVoidFunction = match name {
        "vkGetDeviceQueue" => unsafe {
            install(&DEVICE_QUEUE, pfn, zink_get_queue as PFN_vkGetDeviceQueue)
        },
        "vkQueueSubmit" => unsafe {
            install(
                &QUEUE_SUBMIT,
                pfn,
                zink_queue_submit as vk::PFN_vkQueueSubmit,
            )
        },
        "vkQueueSubmit2" => unsafe {
            install(
                &QUEUE_SUBMIT2,
                pfn,
                zink_queue_submit2 as vk::PFN_vkQueueSubmit2,
            )
        },
        "vkDestroySemaphore" => unsafe {
            install(
                &DESTROY_SEMAPHORE,
                pfn,
                zink_destroy_semaphore as vk::PFN_vkDestroySemaphore,
            )
        },
        "vkCreateSwapchainKHR" => unsafe {
            as_vk_void_fn(create_swapchain as PFN_vkCreateSwapchainKHR)
        },
        "vkDestroySwapchainKHR" => unsafe {
            as_vk_void_fn(destroy_swapchain as PFN_vkDestroySwapchainKHR)
        },
        "vkGetSwapchainImagesKHR" => unsafe {
            as_vk_void_fn(get_swapchain_images as PFN_vkGetSwapchainImagesKHR)
        },
        "vkAcquireNextImageKHR" => unsafe {
            as_vk_void_fn(acquire_next_image as PFN_vkAcquireNextImageKHR)
        },
        "vkQueuePresentKHR" => unsafe { as_vk_void_fn(queue_present as vk::PFN_vkQueuePresentKHR) },
        _ => return None,
    };
    Some(wrapper)
}

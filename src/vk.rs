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
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::{size_of, transmute_copy};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, OnceLock};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindow};

static CREATE_DEVICE: OnceLock<PFN_vkCreateDevice> = OnceLock::new();
static DESTROY_DEVICE: OnceLock<PFN_vkDestroyDevice> = OnceLock::new();
static DEVICE_QUEUE: OnceLock<PFN_vkGetDeviceQueue> = OnceLock::new();
static DESTROY_SEMAPHORE: OnceLock<vk::PFN_vkDestroySemaphore> = OnceLock::new();
static QUEUE_SUBMIT: OnceLock<vk::PFN_vkQueueSubmit> = OnceLock::new();
static QUEUE_SUBMIT2: OnceLock<vk::PFN_vkQueueSubmit2> = OnceLock::new();

static QUEUE_LOCKS: LazyLock<Mutex<HashMap<u64, &'static Mutex<()>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn queue_lock(queue: Queue) -> &'static Mutex<()> {
    let mut locks = QUEUE_LOCKS.lock();
    locks
        .entry(queue.as_raw())
        .or_insert_with(|| Box::leak(Box::new(Mutex::new(()))))
}

const VIRTUAL_SEMAPHORE_SLOTS: usize = 64;
static VIRTUAL_ACQUIRE: LazyLock<[CachePadded<AtomicU64>; VIRTUAL_SEMAPHORE_SLOTS]> =
    LazyLock::new(|| std::array::from_fn(|_| CachePadded::from(AtomicU64::default())));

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
    for slot in table {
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
    create_command_pool: vk::PFN_vkCreateCommandPool,
    allocate_command_buffers: vk::PFN_vkAllocateCommandBuffers,
    begin_command_buffer: vk::PFN_vkBeginCommandBuffer,
    cmd_fill_buffer: vk::PFN_vkCmdFillBuffer,
    end_command_buffer: vk::PFN_vkEndCommandBuffer,
    reset_command_buffer: vk::PFN_vkResetCommandBuffer,
    create_buffer: vk::PFN_vkCreateBuffer,
    get_buffer_memory_requirements: vk::PFN_vkGetBufferMemoryRequirements,
    get_physical_device_memory_properties: vk::PFN_vkGetPhysicalDeviceMemoryProperties,
    allocate_memory: vk::PFN_vkAllocateMemory,
    bind_buffer_memory: vk::PFN_vkBindBufferMemory,
    create_fence: vk::PFN_vkCreateFence,
    reset_fences: vk::PFN_vkResetFences,
    queue_submit: vk::PFN_vkQueueSubmit,
    wait_for_fences: vk::PFN_vkWaitForFences,
}

impl RelayFns {
    unsafe fn load(device: Device, instance: Instance) -> Result<Self, String> {
        unsafe {
            Ok(Self {
                create_command_pool: device_function(device, c"vkCreateCommandPool")?,
                allocate_command_buffers: device_function(device, c"vkAllocateCommandBuffers")?,
                begin_command_buffer: device_function(device, c"vkBeginCommandBuffer")?,
                cmd_fill_buffer: device_function(device, c"vkCmdFillBuffer")?,
                end_command_buffer: device_function(device, c"vkEndCommandBuffer")?,
                reset_command_buffer: device_function(device, c"vkResetCommandBuffer")?,
                create_buffer: device_function(device, c"vkCreateBuffer")?,
                get_buffer_memory_requirements: device_function(
                    device,
                    c"vkGetBufferMemoryRequirements",
                )?,
                get_physical_device_memory_properties: instance_function(
                    instance,
                    c"vkGetPhysicalDeviceMemoryProperties",
                )?,
                allocate_memory: device_function(device, c"vkAllocateMemory")?,
                bind_buffer_memory: device_function(device, c"vkBindBufferMemory")?,
                create_fence: device_function(device, c"vkCreateFence")?,
                reset_fences: device_function(device, c"vkResetFences")?,
                queue_submit: device_function(device, c"vkQueueSubmit")?,
                wait_for_fences: device_function(device, c"vkWaitForFences")?,
            })
        }
    }
}

const RELAY_SLOTS: usize = 8;

struct RelaySlot {
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    used: bool,
}

struct Relay {
    device: Device,
    queue: Queue,
    fns: RelayFns,
    // The pool must outlive the command buffers allocated from it. Relay is
    // process-lifetime, so the handle is intentionally never read again.
    #[allow(dead_code)]
    command_pool: vk::CommandPool,
    slots: Vec<RelaySlot>,
    next_slot: usize,
    anchor_buffer: vk::Buffer,
}

static RELAY: OnceLock<Mutex<Option<Relay>>> = OnceLock::new();

impl Relay {
    unsafe fn new(record: DeviceRecord, queue_record: QueueRecord) -> Result<Self, String> {
        let device = queue_record.device;
        let fns = unsafe { RelayFns::load(device, record.instance)? };

        let mut command_pool = vk::CommandPool::null();
        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(queue_record.family);
        let result = unsafe {
            (fns.create_command_pool)(device, &pool_info, ptr::null(), &mut command_pool)
        };
        if result != VkResult::SUCCESS {
            return Err(format!("vkCreateCommandPool failed: {result:?}"));
        }

        let mut anchor_buffer = vk::Buffer::null();
        let buffer_info = vk::BufferCreateInfo::default()
            .size(4)
            .usage(vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let result =
            unsafe { (fns.create_buffer)(device, &buffer_info, ptr::null(), &mut anchor_buffer) };
        if result != VkResult::SUCCESS {
            return Err(format!("vkCreateBuffer(relay anchor) failed: {result:?}"));
        }

        let mut requirements = vk::MemoryRequirements::default();
        unsafe {
            (fns.get_buffer_memory_requirements)(device, anchor_buffer, &mut requirements);
        }
        let mut memory_properties = vk::PhysicalDeviceMemoryProperties::default();
        unsafe {
            (fns.get_physical_device_memory_properties)(
                record.physical_device,
                &mut memory_properties,
            );
        }
        let memory_type_index = (0..memory_properties.memory_type_count)
            .find(|index| {
                (*index < 32)
                    && ((requirements.memory_type_bits >> *index) & 1) != 0
                    && memory_properties.memory_types[*index as usize]
                        .property_flags
                        .contains(
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )
            })
            .or_else(|| {
                (0..memory_properties.memory_type_count).find(|index| {
                    (*index < 32) && ((requirements.memory_type_bits >> *index) & 1) != 0
                })
            })
            .ok_or_else(|| "no memory type for relay anchor buffer".to_owned())?;
        let allocation = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type_index);
        let mut memory = vk::DeviceMemory::null();
        let result =
            unsafe { (fns.allocate_memory)(device, &allocation, ptr::null(), &mut memory) };
        if result != VkResult::SUCCESS {
            return Err(format!("vkAllocateMemory(relay anchor) failed: {result:?}"));
        }
        let result = unsafe { (fns.bind_buffer_memory)(device, anchor_buffer, memory, 0) };
        if result != VkResult::SUCCESS {
            return Err(format!(
                "vkBindBufferMemory(relay anchor) failed: {result:?}"
            ));
        }

        let mut command_buffers = [vk::CommandBuffer::null(); RELAY_SLOTS];
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(RELAY_SLOTS as u32);
        let result = unsafe {
            (fns.allocate_command_buffers)(device, &allocate, command_buffers.as_mut_ptr())
        };
        if result != VkResult::SUCCESS {
            return Err(format!(
                "vkAllocateCommandBuffers(relay) failed: {result:?}"
            ));
        }

        let mut slots = Vec::with_capacity(RELAY_SLOTS);
        for command_buffer in command_buffers {
            let mut fence = vk::Fence::null();
            let result = unsafe {
                (fns.create_fence)(
                    device,
                    &vk::FenceCreateInfo::default(),
                    ptr::null(),
                    &mut fence,
                )
            };
            if result != VkResult::SUCCESS {
                return Err(format!("vkCreateFence(relay) failed: {result:?}"));
            }
            slots.push(RelaySlot {
                command_buffer,
                fence,
                used: false,
            });
        }

        info!(
            "created Vulkan relay on queue family {}",
            queue_record.family
        );
        Ok(Self {
            device,
            queue: queue_record.queue,
            fns,
            command_pool,
            slots,
            next_slot: 0,
            anchor_buffer,
        })
    }

    /// Present 中继：等待应用的二进制 semaphores，执行锚点命令，再 signal 共享 timeline。
    /// 提交后立即返回；D3D12 队列会等待 timeline，调用方不需要等 Vulkan fence。
    unsafe fn submit_timeline(
        &mut self,
        wait_semaphores: &[vk::Semaphore],
        timeline: vk::Semaphore,
        value: u64,
    ) -> Result<(), String> {
        let device = self.device;
        let queue = self.queue;
        let anchor_buffer = self.anchor_buffer;
        let index = self.next_slot;
        self.next_slot = (index + 1) % self.slots.len();
        let slot = &mut self.slots[index];
        let fns = &self.fns;

        unsafe {
            if slot.used {
                let result = (fns.wait_for_fences)(device, 1, &slot.fence, vk::TRUE, u64::MAX);
                if result != VkResult::SUCCESS {
                    return Err(format!("vkWaitForFences(relay slot) failed: {result:?}"));
                }
            }
            let result = (fns.reset_fences)(device, 1, &slot.fence);
            if result != VkResult::SUCCESS {
                return Err(format!("vkResetFences(relay) failed: {result:?}"));
            }
            let result = (fns.reset_command_buffer)(
                slot.command_buffer,
                vk::CommandBufferResetFlags::empty(),
            );
            if result != VkResult::SUCCESS {
                return Err(format!("vkResetCommandBuffer failed: {result:?}"));
            }

            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            let result = (fns.begin_command_buffer)(slot.command_buffer, &begin);
            if result != VkResult::SUCCESS {
                return Err(format!("vkBeginCommandBuffer failed: {result:?}"));
            }
            (fns.cmd_fill_buffer)(slot.command_buffer, anchor_buffer, 0, 4, 0);
            let result = (fns.end_command_buffer)(slot.command_buffer);
            if result != VkResult::SUCCESS {
                return Err(format!("vkEndCommandBuffer failed: {result:?}"));
            }

            let wait_stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; wait_semaphores.len()];
            let wait_values = vec![0u64; wait_semaphores.len()];
            let signal_values = [value];
            let signals = [timeline];
            let command_buffers = [slot.command_buffer];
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
                command_buffer_count: 1,
                p_command_buffers: command_buffers.as_ptr(),
                signal_semaphore_count: 1,
                p_signal_semaphores: signals.as_ptr(),
                ..Default::default()
            };

            let result = (fns.queue_submit)(queue, 1, &submit, slot.fence);
            if result != VkResult::SUCCESS {
                return Err(format!("vkQueueSubmit(relay) failed: {result:?}"));
            }
            slot.used = true;
        }
        Ok(())
    }

    /// Acquire 只要求输出 semaphore/fence，不等待任何 GPU semaphore，因此可以用空提交异步发出。
    unsafe fn submit_signal_only(
        &mut self,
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
        for slot in &mut self.slots {
            if slot.used {
                unsafe {
                    _ = (self.fns.wait_for_fences)(self.device, 1, &slot.fence, vk::TRUE, u64::MAX);
                }
                slot.used = false;
            }
        }
    }
}

fn relay_records() -> Result<(DeviceRecord, QueueRecord), String> {
    let state = STATE.lock();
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
    Ok((record, queue_record))
}

/// 在图形队列上异步 signal acquire semaphore 或 fence。
unsafe fn relay_acquire_signal(
    signal: Option<vk::Semaphore>,
    fence: Option<vk::Fence>,
) -> Result<(), String> {
    if signal.is_none() && fence.is_none() {
        return Ok(());
    }
    let (record, queue_record) = relay_records()?;
    let lock = queue_lock(queue_record.queue);
    let _queue_guard = lock.lock();
    let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
    if relay.is_none() {
        *relay = Some(unsafe { Relay::new(record, queue_record)? });
    }
    unsafe { relay.as_mut().unwrap().submit_signal_only(signal, fence) }
}

/// 异步提交 present 中继；返回时 Vulkan 提交已入队，D3D12 队列还没执行 Wait。
unsafe fn relay_present_timeline(
    wait_semaphores: &[vk::Semaphore],
    timeline: vk::Semaphore,
    value: u64,
) -> Result<(), String> {
    let (record, queue_record) = relay_records()?;
    let lock = queue_lock(queue_record.queue);
    let _queue_guard = lock.lock();
    let mut relay = RELAY.get_or_init(|| Mutex::new(None)).lock();
    if relay.is_none() {
        *relay = Some(unsafe { Relay::new(record, queue_record)? });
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
    let Ok((_record, queue_record)) = relay_records() else {
        return;
    };
    let lock = queue_lock(queue_record.queue);
    let _queue_guard = lock.lock();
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
    let lock = queue_lock(queue);
    let _guard = lock.lock();
    unsafe { QUEUE_SUBMIT2.get().unwrap_unchecked()(queue, submit_count, p_submits, fence) }
}

unsafe extern "system" fn zink_create(
    physical_device: PhysicalDevice,
    p_create_info: *const DeviceCreateInfo<'_>,
    p_allocator: *const AllocationCallbacks<'_>,
    p_device: *mut Device,
) -> VkResult {
    let result = unsafe {
        CREATE_DEVICE.get().unwrap_unchecked()(
            physical_device,
            p_create_info,
            p_allocator,
            p_device,
        )
    };
    if result.result().is_ok() {
        let device = unsafe { *p_device };
        info!(
            "vkCreateDevice physical_device={:#x}, device={:#x}",
            physical_device.as_raw(),
            device.as_raw()
        );
        let record = DeviceRecord {
            physical_device,
            instance: INSTANCE.get().copied().unwrap_or(Instance::null()),
        };
        STATE.lock().devices.insert(device.as_raw(), record);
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
    STATE.lock().queues.insert(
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
        let mut state = STATE.lock();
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
    let mut state = STATE.lock();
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
    let mut state = STATE.lock();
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
        let state = STATE.lock();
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
    let mut available = vec![PresentModeKHR::FIFO, PresentModeKHR::MAILBOX];
    if dxgi::tearing_supported() {
        available.push(PresentModeKHR::IMMEDIATE);
    }
    info!(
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
            let state = STATE.lock();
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
            let mut state = STATE.lock();
            if state.swapchains.remove(&old_handle).is_some() {
                state.retired_swapchains.insert(old_handle);
                info!("vkCreateSwapchainKHR retiring old swapchain={old_handle:#x}");
            }
        }
    }

    let hwnd = {
        let state = STATE.lock();
        let Some(surface) = state.surfaces.get(&info.surface.as_raw()) else {
            return VkResult::ERROR_SURFACE_LOST_KHR;
        };
        surface.hwnd
    };
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return VkResult::ERROR_SURFACE_LOST_KHR;
    }

    let handle = STATE.lock().next_handle();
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

    STATE.lock().swapchains.insert(
        handle,
        SwapchainRecord {
            device,
            surface: info.surface.as_raw(),
            images: images.clone(),
            acquired: None,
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
        let mut state = STATE.lock();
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
        let state = STATE.lock();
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
    device: Device,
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
    {
        let state = STATE.lock();
        if state.retired_swapchains.contains(&handle) {
            return VkResult::ERROR_OUT_OF_DATE_KHR;
        }
        if !state.swapchains.contains_key(&handle) {
            return VkResult::ERROR_INITIALIZATION_FAILED;
        }
    }
    let image_index = match dxgi::wait_for_available(handle, timeout) {
        Ok(index) => index,
        Err(result) => {
            info!(
                "vkAcquireNextImageKHR swapchain={handle:#x} timeout={timeout} result={result:?}"
            );
            return result;
        }
    };

    {
        let state = STATE.lock();
        let Some(chain) = state.swapchains.get(&handle) else {
            return VkResult::ERROR_INITIALIZATION_FAILED;
        };
        if chain.device != device {
            return VkResult::ERROR_INITIALIZATION_FAILED;
        }
        if chain.acquired.is_some() {
            warn!("vkAcquireNextImageKHR swapchain={handle:#x}: another image is still acquired");
            return VkResult::ERROR_OUT_OF_DATE_KHR;
        }
    }

    let signal = (semaphore != vk::Semaphore::null()).then_some(semaphore);
    let app_fence = (fence != vk::Fence::null()).then_some(fence);
    let signal_started = metrics::start();
    let virtual_acquire = app_fence.is_none() && signal.is_some_and(virtual_acquire_mark);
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

    {
        let mut state = STATE.lock();
        let Some(chain) = state.swapchains.get_mut(&handle) else {
            return VkResult::ERROR_INITIALIZATION_FAILED;
        };
        chain.acquired = Some(image_index);
    }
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
    {
        let state = STATE.lock();
        let Some(chain) = state.swapchains.get(&swapchain) else {
            if state.retired_swapchains.contains(&swapchain) {
                return VkResult::ERROR_OUT_OF_DATE_KHR;
            }
            return VkResult::ERROR_INITIALIZATION_FAILED;
        };
        if chain.acquired != Some(image_index) {
            warn!(
                "vkQueuePresentKHR swapchain={swapchain:#x} image={image_index}: not the acquired image ({:?})",
                chain.acquired
            );
            return VkResult::ERROR_INITIALIZATION_FAILED;
        }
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

    let (ready_semaphore, ready_value) = match dxgi::next_ready_signal(swapchain) {
        Ok(signal) => signal,
        Err(error) => {
            error!("vkQueuePresentKHR: {error}");
            return VkResult::ERROR_INITIALIZATION_FAILED;
        }
    };
    // Submit the Vulkan wait/anchor/timeline signal asynchronously. The D3D12
    // queue waits for that timeline before Present is queued.
    let relay_started = metrics::start();
    let relay_result =
        unsafe { relay_present_timeline(wait_semaphores, ready_semaphore, ready_value) };
    metrics::add_present_relay(relay_started);
    if let Err(error) = relay_result {
        error!("vkQueuePresentKHR relay failed: {error}");
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }
    if let Err(error) = dxgi::present(swapchain, image_index, ready_value) {
        error!("vkQueuePresentKHR: {error}");
        if !info.p_results.is_null() {
            unsafe {
                *info.p_results = VkResult::ERROR_INITIALIZATION_FAILED;
            }
        }
        return VkResult::ERROR_INITIALIZATION_FAILED;
    }

    if let Some(chain) = STATE.lock().swapchains.get_mut(&swapchain) {
        chain.acquired = None
    }

    if !info.p_results.is_null() {
        unsafe {
            *info.p_results = VkResult::SUCCESS;
        }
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

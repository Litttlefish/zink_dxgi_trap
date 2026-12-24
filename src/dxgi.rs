//! DXGI backend: flip-model swapchain, imported backbuffers, waitable acquire
//! and asynchronous present through a shared D3D12 fence.

use super::{DeviceRecord, STATE};
use crate::{WINDOW_PROBE, metrics};
use ash::prelude::VkResult;
use ash::vk::{
    self, Extent2D, ExternalMemoryHandleTypeFlags, ExternalMemoryImageCreateInfo, Handle,
    ImportMemoryWin32HandleInfoKHR, MemoryDedicatedAllocateInfo, PFN_vkAllocateMemory,
    PFN_vkBindImageMemory, PFN_vkCreateImage, PFN_vkDestroyImage, PFN_vkFreeMemory,
    PFN_vkGetImageMemoryRequirements, PFN_vkGetMemoryWin32HandlePropertiesKHR,
    PFN_vkGetPhysicalDeviceMemoryProperties,
};
use crossbeam_utils::CachePadded;
use log::*;
use parking_lot::RwLock;
use rustc_hash::{FxBuildHasher, FxHashMap};
use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::{DropGuard, size_of, transmute_copy};
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::{
    CloseHandle, GENERIC_ALL, HANDLE, HWND, LPARAM, LRESULT, LUID, WAIT_OBJECT_0, WAIT_TIMEOUT,
    WPARAM,
};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_FENCE_FLAG_SHARED, D3D12CreateDevice, ID3D12CommandQueue, ID3D12Device, ID3D12Fence,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING,
    DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1, IDXGIFactory4, IDXGIFactory5, IDXGISwapChain1,
    IDXGISwapChain3,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, RegisterClassW, WNDCLASSW,
    WS_POPUP,
};
use windows::core::PCWSTR;
use windows_core::{Free, Result as WinResult};
use windows_core::{Interface, w};

struct DxgiContext {
    factory: IDXGIFactory4,
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SwapchainProbe {
    pub(crate) dimension: Option<Extent2D>,
    pub(crate) format: Option<vk::Format>,
}

fn dxgi_format_for_vk(format: vk::Format) -> Option<DXGI_FORMAT> {
    match format {
        vk::Format::B8G8R8A8_UNORM => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        vk::Format::A2B10G10R10_UNORM_PACK32 => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        vk::Format::R16G16B16A16_SFLOAT => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        _ => {
            error!("unknown Vk color format");
            None
        }
    }
}

fn vk_format_for_dxgi(format: DXGI_FORMAT) -> Option<vk::Format> {
    match format {
        DXGI_FORMAT_B8G8R8A8_UNORM => Some(vk::Format::B8G8R8A8_UNORM),
        DXGI_FORMAT_R10G10B10A2_UNORM => Some(vk::Format::A2B10G10R10_UNORM_PACK32),
        DXGI_FORMAT_R16G16B16A16_FLOAT => Some(vk::Format::R16G16B16A16_SFLOAT),
        _ => {
            error!("unknown DXGI color format");
            None
        }
    }
}

/// Create a short-lived swapchain on the real HWND so Special K can apply its
/// overrides before the layer asks Zink to commit to a WGL pixel format.
unsafe extern "system" fn color_probe_wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn create_color_probe_window() -> WinResult<HWND> {
    const PROBE_WIDTH: i32 = 854;
    const PROBE_HEIGHT: i32 = 480;
    unsafe {
        let module =
            GetModuleHandleW(None).inspect_err(|e| error!("GetModuleHandleW failed: {e}"))?;
        let class_name = w!("ZinkDXGIProbe");
        let window_class = WNDCLASSW {
            style: Default::default(),
            lpfnWndProc: Some(color_probe_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: module.into(),
            hIcon: Default::default(),
            hCursor: Default::default(),
            hbrBackground: Default::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
        };
        _ = RegisterClassW(&window_class);
        CreateWindowExW(
            Default::default(),
            class_name,
            class_name,
            WS_POPUP,
            0,
            0,
            PROBE_WIDTH,
            PROBE_HEIGHT,
            Some(HWND_MESSAGE),
            None,
            Some(module.into()),
            None,
        )
        .inspect_err(|e| error!("CreateWindowExW failed: {e}"))
    }
}

fn prober(width: u32, height: u32) -> WinResult<DXGI_SWAP_CHAIN_DESC1> {
    let width = width.max(1);
    let height = height.max(1);
    unsafe {
        let hwnd = DropGuard::new(create_color_probe_window()?, |h| _ = DestroyWindow(h));
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
            .inspect_err(|e| error!("probe CreateDXGIFactory2 failed: {e}"))?;
        let record = {
            let state = STATE.read();
            state.devices.values().next().copied()
        };
        let adapter = if let Some(record) = record {
            match physical_device_luid(record.instance, record.physical_device) {
                Ok(luid) => factory
                    .EnumAdapterByLuid(luid)
                    .inspect_err(|e| error!("probe EnumAdapterByLuid failed: {e}"))?,
                Err(e) => {
                    error!("probe physical_device_luid failed: {e}");
                    factory
                        .EnumAdapters1(0)
                        .inspect_err(|e| error!("probe EnumAdapters1 failed: {e}"))?
                }
            }
        } else {
            factory
                .EnumAdapters1(0)
                .inspect_err(|e| error!("probe EnumAdapters1 failed: {e}"))?
        };
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)
            .inspect_err(|e| error!("probe D3D12CreateDevice failed: {e}"))?;
        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            Priority: 0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        let queue: ID3D12CommandQueue = device
            .ok_or_else(|| DXGI_ERROR_DRIVER_INTERNAL_ERROR)?
            .CreateCommandQueue(&queue_desc)
            .inspect_err(|e| error!("probe CreateCommandQueue failed: {e}"))?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: crate::configured_min_image_count(),
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: (DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
                | DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING)
                .0 as _,
        };
        let swapchain: IDXGISwapChain1 = factory
            .CreateSwapChainForHwnd(&queue, *hwnd, &desc, None, None)
            .inspect_err(|e| error!("probe CreateSwapChainForHwnd failed: {e}"))?;
        swapchain
            .GetDesc1()
            .inspect_err(|e| error!("probe GetDesc1 failed: {e}"))
    }
}

pub(crate) fn probe_swapchain() -> SwapchainProbe {
    *WINDOW_PROBE.get_or_init(|| {
        prober(114, 514).map_or_else(
            |_| SwapchainProbe::default(),
            |result| SwapchainProbe {
                dimension: (result.Width != 114 || result.Height != 514).then_some(Extent2D {
                    width: result.Width,
                    height: result.Height,
                }),
                format: (result.Format != DXGI_FORMAT_B8G8R8A8_UNORM)
                    .then(|| vk_format_for_dxgi(result.Format))
                    .flatten(),
            },
        )
    })
}

static CONTEXTS: OnceLock<RwLock<FxHashMap<u64, Arc<DxgiContext>>>> = OnceLock::new();
static SWAPCHAINS: OnceLock<RwLock<FxHashMap<u64, Arc<BackendSwapchain>>>> = OnceLock::new();

fn contexts() -> &'static RwLock<FxHashMap<u64, Arc<DxgiContext>>> {
    CONTEXTS.get_or_init(|| RwLock::new(HashMap::with_hasher(FxBuildHasher)))
}

fn swapchains() -> &'static RwLock<FxHashMap<u64, Arc<BackendSwapchain>>> {
    SWAPCHAINS.get_or_init(|| RwLock::new(HashMap::with_hasher(FxBuildHasher)))
}

#[derive(Clone, Copy)]
struct VkImageFns {
    destroy_image: PFN_vkDestroyImage,
    free_memory: PFN_vkFreeMemory,
}

struct SharedHandleGuard(Option<HANDLE>);

impl SharedHandleGuard {
    fn new(handle: HANDLE) -> Self {
        Self(Some(handle))
    }

    fn take(&mut self) -> HANDLE {
        self.0
            .take()
            .expect("shared handle guard was already consumed")
    }
}

impl Drop for SharedHandleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

struct ImportedImage {
    device: vk::Device,
    fns: VkImageFns,
    image: vk::Image,
    memory: vk::DeviceMemory,
    shared_handle: HANDLE,
    _resource: ID3D12Resource,
}

unsafe impl Send for ImportedImage {}
unsafe impl Sync for ImportedImage {}

impl Drop for ImportedImage {
    fn drop(&mut self) {
        unsafe {
            if self.image != vk::Image::null() {
                (self.fns.destroy_image)(self.device, self.image, ptr::null());
            }
            if self.memory != vk::DeviceMemory::null() {
                (self.fns.free_memory)(self.device, self.memory, ptr::null());
            }
            if self.shared_handle != HANDLE::default() {
                let _ = CloseHandle(self.shared_handle);
            }
        }
    }
}

pub(super) struct BackendSwapchain {
    swapchain: IDXGISwapChain3,
    images: Vec<ImportedImage>,
    d3d_queue: ID3D12CommandQueue,
    waitable: isize,
    sync_interval: u32,
    present_flags: DXGI_PRESENT,
    vk_device: vk::Device,
    ready_fence: ID3D12Fence,
    ready_fence_handle: isize,
    ready_semaphore: vk::Semaphore,
    destroy_semaphore: vk::PFN_vkDestroySemaphore,
    next_ready_value: CachePadded<AtomicU64>,
    pub(super) acquired: CachePadded<AtomicU32>,
}
pub(super) fn backend_for(handle: u64) -> Option<Arc<BackendSwapchain>> {
    swapchains().read().get(&handle).cloned()
}

impl Drop for BackendSwapchain {
    fn drop(&mut self) {
        if self.waitable != 0 {
            unsafe {
                HANDLE(self.waitable as *mut _).free();
            }
        }
        unsafe {
            if self.ready_semaphore != vk::Semaphore::null() {
                (self.destroy_semaphore)(self.vk_device, self.ready_semaphore, ptr::null());
            }
            if self.ready_fence_handle != 0 {
                HANDLE(self.ready_fence_handle as *mut _).free();
            }
        }
    }
}

pub(super) fn wait_for_available(backend: &BackendSwapchain, timeout_ns: u64) -> VkResult<u32> {
    let timeout_ms = if timeout_ns == u64::MAX {
        INFINITE
    } else {
        timeout_ns.div_ceil(1_000_000).min((INFINITE - 1) as u64) as u32
    };
    let wait_started = metrics::start();
    let wait_result =
        unsafe { WaitForSingleObject(HANDLE(backend.waitable as *mut _), timeout_ms) };
    metrics::add_acquire_wait(wait_started);
    if wait_result == WAIT_TIMEOUT {
        return Err(if timeout_ns == 0 {
            vk::Result::NOT_READY
        } else {
            vk::Result::TIMEOUT
        });
    }
    if wait_result != WAIT_OBJECT_0 {
        warn_dxgi_wait_error(wait_result.0);
        return Err(vk::Result::ERROR_INITIALIZATION_FAILED);
    }

    let index = unsafe { backend.swapchain.GetCurrentBackBufferIndex() };
    if index >= backend.images.len() as u32 {
        return Err(vk::Result::ERROR_INITIALIZATION_FAILED);
    }
    Ok(index)
}

fn warn_dxgi_wait_error(code: u32) {
    log::warn!("WaitForSingleObject(swapchain waitable) failed: {code}");
}

#[inline]
pub(super) fn next_ready_signal(backend: &BackendSwapchain) -> (vk::Semaphore, u64) {
    (
        backend.ready_semaphore,
        backend.next_ready_value.fetch_add(1, Ordering::Relaxed) + 1,
    )
}

pub(super) fn present(
    backend: &BackendSwapchain,
    image_index: u32,
    ready_value: u64,
) -> Result<(), String> {
    let current = unsafe { backend.swapchain.GetCurrentBackBufferIndex() };
    if current != image_index {
        return Err(format!(
            "Present image {image_index} is not the current DXGI backbuffer {current}"
        ));
    }
    let wait_call_started = metrics::start();
    let wait_result = unsafe { backend.d3d_queue.Wait(&backend.ready_fence, ready_value) };
    metrics::add_d3d12_wait(wait_call_started);
    wait_result.map_err(|error| format!("ID3D12CommandQueue::Wait failed: {error}"))?;
    let present_started = metrics::start();
    let result = unsafe {
        backend
            .swapchain
            .Present(backend.sync_interval, backend.present_flags)
    };
    metrics::add_dxgi_present(present_started);
    result.ok().map_err(|error| {
        format!(
            "IDXGISwapChain3::Present failed: {error:?} (HRESULT {:#x})",
            result.0
        )
    })
}

fn real_gipa() -> Option<vk::PFN_vkGetInstanceProcAddr> {
    unsafe { super::GIPA }
}

fn real_gdpa() -> Option<vk::PFN_vkGetDeviceProcAddr> {
    unsafe { super::GDPA }
}

unsafe fn instance_function<T: Copy>(instance: vk::Instance, name: &CStr) -> Result<T, String> {
    let gipa = real_gipa().ok_or_else(|| "real GIPA is not available".to_owned())?;
    let pfn = unsafe { gipa(instance, name.as_ptr()) }.ok_or_else(|| {
        format!(
            "Vulkan instance function {} is unavailable",
            name.to_string_lossy()
        )
    })?;
    assert_eq!(size_of::<T>(), size_of::<vk::PFN_vkVoidFunction>());
    Ok(unsafe { transmute_copy(&pfn) })
}

unsafe fn device_function<T: Copy>(device: vk::Device, name: &CStr) -> Result<T, String> {
    let gdpa = real_gdpa().ok_or_else(|| "real GDPA is not available".to_owned())?;
    let pfn = unsafe { gdpa(device, name.as_ptr()) }.ok_or_else(|| {
        format!(
            "Vulkan device function {} is unavailable",
            name.to_string_lossy()
        )
    })?;
    assert_eq!(size_of::<T>(), size_of::<vk::PFN_vkVoidFunction>());
    Ok(unsafe { transmute_copy(&pfn) })
}

fn physical_device_luid(
    instance: vk::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<LUID, String> {
    let get_properties: vk::PFN_vkGetPhysicalDeviceProperties2 =
        unsafe { instance_function(instance, c"vkGetPhysicalDeviceProperties2")? };

    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2 {
        p_next: &mut id as *mut _ as _,
        ..Default::default()
    };
    unsafe {
        get_properties(physical_device, &mut properties);
    }
    if id.device_luid_valid == vk::FALSE {
        return Err("physical device did not report a valid LUID".to_owned());
    }

    let low = u32::from_le_bytes(id.device_luid[0..4].try_into().unwrap());
    let high = i32::from_le_bytes(id.device_luid[4..8].try_into().unwrap());
    Ok(LUID {
        LowPart: low,
        HighPart: high,
    })
}

fn create_context(record: DeviceRecord) -> Result<Arc<DxgiContext>, String> {
    let luid = physical_device_luid(record.instance, record.physical_device)?;
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
            .map_err(|error| format!("CreateDXGIFactory2 failed: {error}"))?;
        let adapter: IDXGIAdapter1 = factory
            .EnumAdapterByLuid(luid)
            .map_err(|error| format!("EnumAdapterByLuid failed: {error}"))?;

        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)
            .map_err(|error| format!("D3D12CreateDevice failed: {error}"))?;
        let device = device.ok_or_else(|| "D3D12CreateDevice returned no device".to_owned())?;

        let desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            Priority: 0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&desc)
            .map_err(|error| format!("CreateCommandQueue failed: {error}"))?;

        Ok(Arc::new(DxgiContext {
            factory,
            device,
            queue,
        }))
    }
}

fn context_for(device: vk::Device) -> Result<Arc<DxgiContext>, String> {
    if let Some(context) = contexts().read().get(&device.as_raw()) {
        return Ok(Arc::clone(context));
    }

    let record = {
        let state = STATE.read();
        state
            .devices
            .get(&device.as_raw())
            .copied()
            .ok_or_else(|| format!("VkDevice {:#x} is not in the device table", device.as_raw()))?
    };
    let context = create_context(record)?;
    let mut map = contexts().write();
    Ok(Arc::clone(
        map.entry(device.as_raw())
            .or_insert_with(|| Arc::clone(&context)),
    ))
}

unsafe fn create_ready_timeline(
    context: &DxgiContext,
    device: vk::Device,
) -> Result<
    (
        ID3D12Fence,
        HANDLE,
        vk::Semaphore,
        vk::PFN_vkDestroySemaphore,
    ),
    String,
> {
    let create_semaphore: vk::PFN_vkCreateSemaphore =
        unsafe { device_function(device, c"vkCreateSemaphore")? };
    let import_semaphore: vk::PFN_vkImportSemaphoreWin32HandleKHR =
        unsafe { device_function(device, c"vkImportSemaphoreWin32HandleKHR")? };
    let destroy_semaphore: vk::PFN_vkDestroySemaphore =
        unsafe { device_function(device, c"vkDestroySemaphore")? };

    let fence: ID3D12Fence = unsafe {
        context
            .device
            .CreateFence(0, D3D12_FENCE_FLAG_SHARED)
            .map_err(|error| format!("CreateFence(shared timeline) failed: {error}"))?
    };
    let handle = unsafe {
        context
            .device
            .CreateSharedHandle(&fence, None, GENERIC_ALL.0, PCWSTR::null())
            .map_err(|error| format!("CreateSharedHandle(fence) failed: {error}"))?
    };
    let mut handle_guard = SharedHandleGuard::new(handle);

    let create_info = vk::SemaphoreCreateInfo {
        p_next: &mut vk::SemaphoreTypeCreateInfo {
            semaphore_type: vk::SemaphoreType::TIMELINE,
            initial_value: 0,
            ..Default::default()
        } as *mut _ as _,
        ..Default::default()
    };
    let mut semaphore = vk::Semaphore::null();
    let result = unsafe { create_semaphore(device, &create_info, ptr::null(), &mut semaphore) };
    if result != vk::Result::SUCCESS {
        return Err(format!("vkCreateSemaphore(timeline) failed: {result:?}"));
    }

    let import = vk::ImportSemaphoreWin32HandleInfoKHR {
        semaphore,
        handle_type: vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE,
        handle: handle.0 as _,
        ..Default::default()
    };
    let result = unsafe { import_semaphore(device, &import) };
    if result != vk::Result::SUCCESS {
        unsafe {
            destroy_semaphore(device, semaphore, ptr::null());
        }
        return Err(format!(
            "vkImportSemaphoreWin32HandleKHR(timeline) failed: {result:?}"
        ));
    }

    Ok((fence, handle_guard.take(), semaphore, destroy_semaphore))
}

pub(super) fn tearing_supported() -> bool {
    static TEARING_SUPPORTED: OnceLock<bool> = OnceLock::new();
    *TEARING_SUPPORTED.get_or_init(|| unsafe {
        let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory5>(DXGI_CREATE_FACTORY_FLAGS(0)) else {
            return false;
        };
        let mut supported = windows_core::BOOL(0);
        factory
            .CheckFeatureSupport(
                DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                (&mut supported as *mut windows_core::BOOL).cast(),
                size_of::<windows_core::BOOL>() as u32,
            )
            .is_ok()
            && supported.as_bool()
    })
}

#[allow(clippy::too_many_arguments)]
fn import_backbuffer(
    context: &DxgiContext,
    device: vk::Device,
    physical_device: vk::PhysicalDevice,
    resource: ID3D12Resource,
    format: vk::Format,
    extent: vk::Extent2D,
    usage: vk::ImageUsageFlags,
    create_image: PFN_vkCreateImage,
    get_handle_properties: PFN_vkGetMemoryWin32HandlePropertiesKHR,
    get_image_requirements: PFN_vkGetImageMemoryRequirements,
    get_memory_properties: PFN_vkGetPhysicalDeviceMemoryProperties,
    allocate_memory: PFN_vkAllocateMemory,
    bind_image_memory: PFN_vkBindImageMemory,
    destroy_image: PFN_vkDestroyImage,
    free_memory: PFN_vkFreeMemory,
) -> Result<ImportedImage, String> {
    unsafe {
        let shared_handle = context
            .device
            .CreateSharedHandle(&resource, None, GENERIC_ALL.0, PCWSTR::null())
            .map_err(|error| format!("CreateSharedHandle(backbuffer) failed: {error}"))?;
        let mut guard = SharedHandleGuard::new(shared_handle);

        let mut external = ExternalMemoryImageCreateInfo {
            handle_types: ExternalMemoryHandleTypeFlags::D3D12_RESOURCE,
            ..Default::default()
        };
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: extent.width,
                height: extent.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external);
        let mut image = vk::Image::null();
        let result = create_image(device, &image_info, ptr::null(), &mut image);
        if result != vk::Result::SUCCESS {
            return Err(format!(
                "vkCreateImage(imported backbuffer) failed: {result:?}"
            ));
        }

        let mut image_fns = ImportedImage {
            device,
            fns: VkImageFns {
                destroy_image,
                free_memory,
            },
            image,
            memory: vk::DeviceMemory::null(),
            shared_handle: guard.take(),
            _resource: resource,
        };

        let mut handle_properties = vk::MemoryWin32HandlePropertiesKHR::default();
        let result = get_handle_properties(
            device,
            vk::ExternalMemoryHandleTypeFlags::D3D12_RESOURCE,
            image_fns.shared_handle.0 as isize,
            &mut handle_properties,
        );
        if result != vk::Result::SUCCESS {
            return Err(format!(
                "vkGetMemoryWin32HandlePropertiesKHR failed: {result:?}"
            ));
        }

        let mut requirements = vk::MemoryRequirements::default();
        get_image_requirements(device, image, &mut requirements);
        let mut memory_properties = vk::PhysicalDeviceMemoryProperties::default();
        get_memory_properties(physical_device, &mut memory_properties);

        let supported_types = handle_properties.memory_type_bits & requirements.memory_type_bits;
        let memory_type_index = (0..memory_properties.memory_type_count)
            .find(|index| {
                (*index < 32)
                    && ((supported_types >> index) & 1) != 0
                    && memory_properties.memory_types[*index as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .ok_or_else(|| "no DEVICE_LOCAL memory type accepts the D3D12 resource".to_owned())?;

        let mut import = ImportMemoryWin32HandleInfoKHR {
            handle_type: vk::ExternalMemoryHandleTypeFlags::D3D12_RESOURCE,
            handle: image_fns.shared_handle.0 as _,
            p_next: &mut MemoryDedicatedAllocateInfo {
                image,
                ..Default::default()
            } as *mut _ as _,
            ..Default::default()
        };
        let allocation = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut import);

        let mut memory = vk::DeviceMemory::null();
        let result = allocate_memory(device, &allocation, ptr::null(), &mut memory);
        if result != vk::Result::SUCCESS {
            return Err(format!(
                "vkAllocateMemory(imported backbuffer) failed: {result:?}"
            ));
        }
        image_fns.memory = memory;
        let result = bind_image_memory(device, image, memory, 0);
        if result != vk::Result::SUCCESS {
            return Err(format!("vkBindImageMemory failed: {result:?}"));
        }
        Ok(image_fns)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_swapchain(
    handle: u64,
    device: vk::Device,
    hwnd: HWND,
    count: u32,
    width: u32,
    height: u32,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
    present_mode: vk::PresentModeKHR,
) -> Result<Vec<vk::Image>, String> {
    let dxgi_format = dxgi_format_for_vk(format)
        .ok_or_else(|| format!("unsupported swapchain format: {format:?}"))?;

    let tearing = tearing_supported();
    let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    let (sync_interval, present_flags) = match present_mode {
        vk::PresentModeKHR::FIFO => (1, DXGI_PRESENT(0)),
        // Approximate Vulkan MAILBOX with an unthrottled flip-model Present
        // that does not enable tearing.
        vk::PresentModeKHR::MAILBOX => (0, DXGI_PRESENT(0)),
        vk::PresentModeKHR::IMMEDIATE if tearing => {
            flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING;
            (0, DXGI_PRESENT_ALLOW_TEARING)
        }
        other => return Err(format!("unsupported present mode: {other:?}")),
    };

    let context = context_for(device)?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: dxgi_format,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: count,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: flags.0 as u32,
    };

    let (swapchain, mut waitable_guard) = unsafe {
        let swapchain1: IDXGISwapChain1 = context
            .factory
            .CreateSwapChainForHwnd(&context.queue, hwnd, &desc, None, None)
            .map_err(|error| format!("CreateSwapChainForHwnd failed: {error}"))?;
        let swapchain: IDXGISwapChain3 = swapchain1
            .cast()
            .map_err(|error| format!("IDXGISwapChain3 cast failed: {error}"))?;
        let actual = swapchain
            .GetDesc1()
            .map_err(|error| format!("GetDesc1 failed: {error}"))?;
        if actual.Width != width
            || actual.Height != height
            || actual.Format != dxgi_format
            || actual.BufferCount != count
        {
            return Err(format!(
                "swapchain was modified: requested {}x{} {:?} x{}, got {}x{} {:?} x{}",
                width,
                height,
                dxgi_format,
                count,
                actual.Width,
                actual.Height,
                actual.Format,
                actual.BufferCount
            ));
        }
        swapchain
            .SetMaximumFrameLatency(crate::configured_max_frame_latency())
            .map_err(|error| format!("SetMaximumFrameLatency failed: {error}"))?;
        let waitable = swapchain.GetFrameLatencyWaitableObject();
        if waitable.0.is_null() {
            return Err("GetFrameLatencyWaitableObject returned null".to_owned());
        }
        (swapchain, SharedHandleGuard::new(waitable))
    };

    let record = {
        let state = STATE.read();
        state
            .devices
            .get(&device.as_raw())
            .copied()
            .ok_or_else(|| "device disappeared from the state table".to_owned())?
    };

    let (
        create_image,
        get_handle_properties,
        get_image_requirements,
        get_memory_properties,
        allocate_memory,
        bind_image_memory,
        destroy_image,
        free_memory,
    ): (
        PFN_vkCreateImage,
        PFN_vkGetMemoryWin32HandlePropertiesKHR,
        PFN_vkGetImageMemoryRequirements,
        PFN_vkGetPhysicalDeviceMemoryProperties,
        PFN_vkAllocateMemory,
        PFN_vkBindImageMemory,
        PFN_vkDestroyImage,
        PFN_vkFreeMemory,
    ) = unsafe {
        (
            device_function(device, c"vkCreateImage")?,
            device_function(device, c"vkGetMemoryWin32HandlePropertiesKHR")?,
            device_function(device, c"vkGetImageMemoryRequirements")?,
            instance_function(record.instance, c"vkGetPhysicalDeviceMemoryProperties")?,
            device_function(device, c"vkAllocateMemory")?,
            device_function(device, c"vkBindImageMemory")?,
            device_function(device, c"vkDestroyImage")?,
            device_function(device, c"vkFreeMemory")?,
        )
    };

    let extent = vk::Extent2D { width, height };
    let mut images = Vec::with_capacity(count as usize);
    for index in 0..count {
        let resource: ID3D12Resource = unsafe { swapchain.GetBuffer(index) }
            .map_err(|error| format!("GetBuffer({index}) failed: {error}"))?;
        let image = import_backbuffer(
            &context,
            device,
            record.physical_device,
            resource,
            format,
            extent,
            usage,
            create_image,
            get_handle_properties,
            get_image_requirements,
            get_memory_properties,
            allocate_memory,
            bind_image_memory,
            destroy_image,
            free_memory,
        )?;
        images.push(image);
    }

    let image_handles = images.iter().map(|image| image.image).collect();
    let (ready_fence, ready_fence_handle, ready_semaphore, destroy_semaphore) =
        unsafe { create_ready_timeline(&context, device)? };
    let backend = Arc::new(BackendSwapchain {
        swapchain,
        images,
        d3d_queue: context.queue.clone(),
        waitable: waitable_guard.take().0 as isize,
        sync_interval,
        present_flags,
        vk_device: device,
        ready_fence,
        ready_fence_handle: ready_fence_handle.0 as isize,
        ready_semaphore,
        destroy_semaphore,
        next_ready_value: AtomicU64::default().into(),
        acquired: CachePadded::new(u32::MAX.into()),
    });
    swapchains().write().insert(handle, backend);
    Ok(image_handles)
}

pub(super) fn destroy_swapchain(handle: u64) {
    let _ = swapchains().write().remove(&handle);
}

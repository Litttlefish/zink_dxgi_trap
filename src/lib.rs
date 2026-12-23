//! 启动壳、WSI 状态和 GetProcAddress / GIPA / GDPA 的 hook 入口。
//! Vulkan 处理函数在 vk.rs，DXGI/D3D12 后端在 dxgi.rs。

mod dxgi;
mod vk;

pub(crate) mod metrics {
    use parking_lot::Mutex;
    use std::sync::LazyLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    const REPORT_FRAMES: u64 = 600;

    static FRAMES: AtomicU64 = AtomicU64::new(0);
    static ACQUIRE_WAIT_NS: AtomicU64 = AtomicU64::new(0);
    static ACQUIRE_SIGNAL_NS: AtomicU64 = AtomicU64::new(0);
    static PRESENT_RELAY_NS: AtomicU64 = AtomicU64::new(0);
    static D3D12_WAIT_NS: AtomicU64 = AtomicU64::new(0);
    static DXGI_PRESENT_NS: AtomicU64 = AtomicU64::new(0);
    static WINDOW_START: LazyLock<Mutex<Instant>> = LazyLock::new(|| Mutex::new(Instant::now()));
    static PROFILE_ENABLED: LazyLock<bool> = LazyLock::new(|| crate::CONFIG.profile);

    fn nanos(duration: Duration) -> u64 {
        duration.as_nanos().min(u64::MAX as u128) as u64
    }

    pub(crate) fn start() -> Option<Instant> {
        (*PROFILE_ENABLED).then(Instant::now)
    }

    pub(crate) fn add_acquire_wait(started: Option<Instant>) {
        if let Some(started) = started {
            ACQUIRE_WAIT_NS.fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        }
    }

    pub(crate) fn add_acquire_signal(started: Option<Instant>) {
        if let Some(started) = started {
            ACQUIRE_SIGNAL_NS.fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        }
    }

    pub(crate) fn add_present_relay(started: Option<Instant>) {
        if let Some(started) = started {
            PRESENT_RELAY_NS.fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        }
    }

    pub(crate) fn add_d3d12_wait(started: Option<Instant>) {
        if let Some(started) = started {
            D3D12_WAIT_NS.fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        }
    }

    pub(crate) fn add_dxgi_present(started: Option<Instant>) {
        if let Some(started) = started {
            DXGI_PRESENT_NS.fetch_add(nanos(started.elapsed()), Ordering::Relaxed);
        }
    }

    pub(crate) fn on_present() {
        if !*PROFILE_ENABLED {
            return;
        }
        let frames = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        if frames == 1 {
            *WINDOW_START.lock() = Instant::now();
        }
        if !frames.is_multiple_of(REPORT_FRAMES) {
            return;
        }
        let now = Instant::now();
        let elapsed = {
            let mut start = WINDOW_START.lock();
            let elapsed = now.duration_since(*start);
            *start = now;
            elapsed
        };
        let acquire_wait = ACQUIRE_WAIT_NS.swap(0, Ordering::Relaxed);
        let acquire_signal = ACQUIRE_SIGNAL_NS.swap(0, Ordering::Relaxed);
        let present_relay = PRESENT_RELAY_NS.swap(0, Ordering::Relaxed);
        let d3d12_wait = D3D12_WAIT_NS.swap(0, Ordering::Relaxed);
        let dxgi_present = DXGI_PRESENT_NS.swap(0, Ordering::Relaxed);
        let divisor = REPORT_FRAMES as f64 * 1000.0;
        log::info!(
            target: "zink_dxgi_trap::profile",
            "frames={REPORT_FRAMES} fps={:.1} acquire.wait={:.1}us acquire.signal={:.1}us present.relay={:.1}us d3d12.wait_call={:.1}us dxgi.present={:.1}us",
            REPORT_FRAMES as f64 / elapsed.as_secs_f64(),
            acquire_wait as f64 / divisor,
            acquire_signal as f64 / divisor,
            present_relay as f64 / divisor,
            d3d12_wait as f64 / divisor,
            dxgi_present as f64 / divisor,
        );
    }
}

use ash::vk::{
    Device, Image, Instance, PFN_vkGetDeviceProcAddr, PFN_vkGetInstanceProcAddr,
    PFN_vkVoidFunction, PhysicalDevice, Queue,
};
use core::ffi::c_void;
use flexi_logger::{DeferredNow, LevelFilter, Logger, LoggerHandle, Record, WriteMode};
use log::{error, info, warn};
use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::mem::transmute;
use std::path::PathBuf;
use std::sync::{LazyLock, OnceLock};
use windows::Win32::{
    Foundation::*,
    Graphics::{
        Gdi::{HDC, WindowFromDC},
        OpenGL::PIXELFORMATDESCRIPTOR,
    },
    System::{LibraryLoader::*, Threading::*},
};
use windows_core::*;

use crate::dxgi::probe_swapchain;

#[derive(Debug, Default, Deserialize, PartialEq, Eq, Clone, Copy)]
enum ConfigLogLevel {
    Trace,
    Debug,
    #[default]
    Info,
    Warn,
    Error,
    Never,
}

impl From<ConfigLogLevel> for LevelFilter {
    fn from(value: ConfigLogLevel) -> Self {
        match value {
            ConfigLogLevel::Trace => Self::Trace,
            ConfigLogLevel::Debug => Self::Debug,
            ConfigLogLevel::Info => Self::Info,
            ConfigLogLevel::Warn => Self::Warn,
            ConfigLogLevel::Error => Self::Error,
            ConfigLogLevel::Never => Self::Off,
        }
    }
}

#[derive(Debug, Default)]
enum ConfigSource {
    #[default]
    Success,
    NoParse(toml::de::Error),
    NoFile,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct Config {
    #[serde(skip)]
    source: ConfigSource,
    log_level: ConfigLogLevel,
    module: Option<PathBuf>,
    min_image_count: Option<u32>,
    max_frame_latency: Option<u32>,
    profile: bool,
}

impl Config {
    fn load() -> Self {
        std::fs::read_to_string("zink_config.toml").map_or_else(
            |_| Self::new_with_source(ConfigSource::NoFile),
            |text| {
                toml::from_str::<Self>(&text)
                    .unwrap_or_else(|error| Self::new_with_source(ConfigSource::NoParse(error)))
            },
        )
    }
    fn new_with_source(source: ConfigSource) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }
}

static CONFIG: LazyLock<Config> = LazyLock::new(Config::load);
static LOGGER_HANDLE: OnceLock<LoggerHandle> = OnceLock::new();

link!("ntdll.dll" "system" fn NtCreateThreadEx(handle: *mut HANDLE, access: THREAD_ACCESS_RIGHTS, objattrib: *mut c_void, process: HANDLE, routine: *mut (), args: *mut c_void, create_flags: u32, zero_bits: usize, stack_size: usize, max_stack_size: usize, attrib_list: *mut c_void) -> NTSTATUS);

const FIRST_FAKE_HANDLE: u64 = 0x2000_0000_0000;
const MIN_IMAGE_COUNT: u32 = 2;
const MAX_IMAGE_COUNT: u32 = 16;

pub(crate) fn configured_min_image_count() -> u32 {
    CONFIG
        .min_image_count
        .unwrap_or(MIN_IMAGE_COUNT)
        .clamp(MIN_IMAGE_COUNT, MAX_IMAGE_COUNT)
}

pub(crate) fn configured_max_frame_latency() -> u32 {
    CONFIG.max_frame_latency.unwrap_or(1).clamp(1, 16)
}

type WglGetProcAddressFn = unsafe extern "system" fn(PCSTR) -> FARPROC;
type WglChoosePixelFormatArbFn =
    unsafe extern "system" fn(HDC, *const i32, *const f32, u32, *mut i32, *mut u32) -> BOOL;
type ChoosePixelFormatFn = unsafe extern "system" fn(HDC, *const PIXELFORMATDESCRIPTOR) -> i32;
type SetPixelFormatFn = unsafe extern "system" fn(HDC, i32, *const PIXELFORMATDESCRIPTOR) -> BOOL;

static mut WGL_GET_PROC_ADDRESS: Option<WglGetProcAddressFn> = None;
static WGL_CHOOSE_PIXEL_FORMAT_ARB: OnceLock<WglChoosePixelFormatArbFn> = OnceLock::new();
static mut ZINK_WGL_CHOOSE_PIXEL_FORMAT: Option<ChoosePixelFormatFn> = None;
static mut ZINK_WGL_SET_PIXEL_FORMAT: Option<SetPixelFormatFn> = None;
pub(crate) static WINDOW_PROBE: OnceLock<dxgi::SwapchainProbe> = OnceLock::new();

// #[derive(Clone, Copy, Debug)]
// struct ColorDecision {
//     force_r10: bool,
// }

// pub(crate) fn probe_for_hwnd(hwnd: HWND) -> Option<dxgi::SwapchainProbe> {
//     WINDOW_PROBES.lock().get(&(hwnd.0 as isize)).copied()
// }

const WGL_COLOR_BITS_ARB: i32 = 0x2014;
const WGL_RED_BITS_ARB: i32 = 0x2015;
const WGL_GREEN_BITS_ARB: i32 = 0x2017;
const WGL_BLUE_BITS_ARB: i32 = 0x2019;
const WGL_ALPHA_BITS_ARB: i32 = 0x201b;
const WGL_PIXEL_TYPE_ARB: i32 = 0x2013;
const WGL_TYPE_RGBA_ARB: i32 = 0x202b;
const WGL_TYPE_RGBA_FLOAT_ARB: i32 = 0x21a0;

// fn farproc_as<T: Copy>(pfn: FARPROC) -> Option<T> {
//     pfn?;
//     if std::mem::size_of::<T>() != std::mem::size_of::<FARPROC>() {
//         return None;
//     }
//     Some(unsafe { std::mem::transmute_copy(&pfn) })
// }

// fn farproc_from<T: Copy>(function: T) -> FARPROC {
//     if std::mem::size_of::<T>() != std::mem::size_of::<FARPROC>() {
//         return None;
//     }
//     Some(unsafe { std::mem::transmute_copy(&function) })
// }

// fn probe_hwnd_override(hwnd: HWND) -> Option<dxgi::SwapchainProbe> {
//     if unsafe { GetModuleHandleW(w!("SpecialK64.dll")) }.is_err() {
//         return None;
//     }
//     if hwnd.0.is_null() {
//         warn!("WGL SK probe: HDC has no window");
//         return None;
//     }
//     let mut rect = RECT::default();
//     if let Err(error) = unsafe { GetClientRect(hwnd, &mut rect) } {
//         warn!("wglChoosePixelFormatARB: GetClientRect failed: {error:?}");
//         return None;
//     }
//     let width = (rect.right - rect.left).max(1) as u32;
//     let height = (rect.bottom - rect.top).max(1) as u32;
//     match dxgi::probe_swapchain(hwnd, width, height) {
//         Some(probe) => {
//             info!(
//                 "SK swapchain probe hwnd={:#x}: request={}x{} BGRA8 -> actual={}x{} {:?}",
//                 hwnd.0 as usize, width, height, probe.width, probe.height, probe.format
//             );
//             Some(probe)
//         }
//         _ => {
//             warn!("SK swapchain probe failed");
//             None
//         }
//     }
// }

// pub(crate) fn refresh_probe_for_hwnd(hwnd: HWND) -> Option<dxgi::SwapchainProbe> {
//     let probed = probe_hwnd_override(hwnd)?;
//     WINDOW_PROBES.lock().insert(hwnd.0 as isize, probed);
//     Some(probed)
// }

fn r10_attrib_list(original: *const i32) -> Vec<i32> {
    let mut result = Vec::new();
    if !original.is_null() {
        let mut cursor = original;
        for _ in 0..128 {
            let key = unsafe { *cursor };
            if key == 0 {
                break;
            }
            let value = unsafe { *cursor.add(1) };
            if !matches!(
                key,
                WGL_COLOR_BITS_ARB
                    | WGL_RED_BITS_ARB
                    | WGL_GREEN_BITS_ARB
                    | WGL_BLUE_BITS_ARB
                    | WGL_ALPHA_BITS_ARB
                    | WGL_PIXEL_TYPE_ARB
            ) {
                result.push(key);
                result.push(value);
            }
            cursor = unsafe { cursor.add(2) };
        }
    }
    result.extend_from_slice(&[
        WGL_RED_BITS_ARB,
        10,
        WGL_GREEN_BITS_ARB,
        10,
        WGL_BLUE_BITS_ARB,
        10,
        WGL_ALPHA_BITS_ARB,
        2,
        WGL_COLOR_BITS_ARB,
        32,
        WGL_PIXEL_TYPE_ARB,
        WGL_TYPE_RGBA_ARB,
        0,
    ]);
    result
}

fn r16_attrib_list(original: *const i32) -> Vec<i32> {
    let mut result = Vec::new();
    if !original.is_null() {
        let mut cursor = original;
        for _ in 0..128 {
            let key = unsafe { *cursor };
            if key == 0 {
                break;
            }
            let value = unsafe { *cursor.add(1) };
            if !matches!(
                key,
                WGL_COLOR_BITS_ARB
                    | WGL_RED_BITS_ARB
                    | WGL_GREEN_BITS_ARB
                    | WGL_BLUE_BITS_ARB
                    | WGL_ALPHA_BITS_ARB
                    | WGL_PIXEL_TYPE_ARB
            ) {
                result.push(key);
                result.push(value);
            }
            cursor = unsafe { cursor.add(2) };
        }
    }
    result.extend_from_slice(&[
        WGL_RED_BITS_ARB,
        16,
        WGL_GREEN_BITS_ARB,
        16,
        WGL_BLUE_BITS_ARB,
        16,
        WGL_ALPHA_BITS_ARB,
        16,
        WGL_COLOR_BITS_ARB,
        64,
        WGL_PIXEL_TYPE_ARB,
        WGL_TYPE_RGBA_FLOAT_ARB,
        0,
    ]);
    result
}

unsafe extern "system" fn wgl_choose_pixel_format_arb(
    hdc: HDC,
    pi_attrib_list: *const i32,
    pf_attrib_list: *const f32,
    max_formats: u32,
    formats: *mut i32,
    num_formats: *mut u32,
) -> BOOL {
    let real = unsafe { *WGL_CHOOSE_PIXEL_FORMAT_ARB.get().unwrap_unchecked() };
    if let Some(overrided) = probe_swapchain().format {
        match overrided {
            ash::vk::Format::A2B10G10R10_UNORM_PACK32 => {
                let forced = r10_attrib_list(pi_attrib_list);
                let result = unsafe {
                    real(
                        hdc,
                        forced.as_ptr(),
                        pf_attrib_list,
                        max_formats,
                        formats,
                        num_formats,
                    )
                };
                if result.as_bool() {
                    let count = if num_formats.is_null() {
                        0
                    } else {
                        unsafe { *num_formats }
                    };
                    info!(
                        "wglChoosePixelFormatARB forced R10G10B10A2: formats={count}, first={:#x}",
                        if formats.is_null() || count == 0 {
                            0
                        } else {
                            unsafe { *formats }
                        }
                    );
                    return result;
                }
                warn!(
                    "wglChoosePixelFormatARB R10 force failed, falling back to original attributes"
                );
            }
            ash::vk::Format::R16G16B16A16_SFLOAT => {
                let forced = r16_attrib_list(pi_attrib_list);
                let result = unsafe {
                    real(
                        hdc,
                        forced.as_ptr(),
                        pf_attrib_list,
                        max_formats,
                        formats,
                        num_formats,
                    )
                };
                if result.as_bool() {
                    let count = if num_formats.is_null() {
                        0
                    } else {
                        unsafe { *num_formats }
                    };
                    info!(
                        "wglChoosePixelFormatARB forced R16G16B16A16: formats={count}, first={:#x}",
                        if formats.is_null() || count == 0 {
                            0
                        } else {
                            unsafe { *formats }
                        }
                    );
                    return result;
                }
                warn!(
                    "wglChoosePixelFormatARB R16 force failed, falling back to original attributes"
                );
            }
            _ => unreachable!(),
        }
    }
    unsafe {
        real(
            hdc,
            pi_attrib_list,
            pf_attrib_list,
            max_formats,
            formats,
            num_formats,
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DeviceRecord {
    pub(crate) physical_device: PhysicalDevice,
    pub(crate) instance: Instance,
}

#[derive(Clone, Copy)]
pub(crate) struct QueueRecord {
    pub(crate) device: Device,
    pub(crate) queue: Queue,
    pub(crate) family: u32,
}

pub(crate) struct SurfaceRecord {
    pub(crate) hwnd: HWND,
    pub(crate) physical_devices: Vec<PhysicalDevice>,
}

unsafe impl Send for SurfaceRecord {}
unsafe impl Sync for SurfaceRecord {}

pub(crate) struct SwapchainRecord {
    pub(crate) device: Device,
    pub(crate) surface: u64,
    pub(crate) images: Vec<Image>,
    pub(crate) acquired: Option<u32>,
}

unsafe impl Send for SwapchainRecord {}
unsafe impl Sync for SwapchainRecord {}

#[derive(Default)]
pub(crate) struct WsiState {
    next_handle: u64,
    pub(crate) surfaces: HashMap<u64, SurfaceRecord>,
    pub(crate) swapchains: HashMap<u64, SwapchainRecord>,
    pub(crate) retired_swapchains: HashSet<u64>,
    pub(crate) devices: HashMap<u64, DeviceRecord>,
    pub(crate) queues: HashMap<u64, QueueRecord>,
}

impl WsiState {
    pub(crate) fn next_handle(&mut self) -> u64 {
        if self.next_handle < FIRST_FAKE_HANDLE {
            self.next_handle = FIRST_FAKE_HANDLE;
        }
        let handle = self.next_handle;
        self.next_handle += 1;
        handle
    }
}

pub(crate) static STATE: LazyLock<Mutex<WsiState>> = LazyLock::new(Mutex::default);
pub(crate) static INSTANCE: OnceLock<Instance> = OnceLock::new();

// dxgi.rs 通过这些真实入口解析 Vulkan 图像导入所需的函数。
pub(crate) static mut GIPA: Option<PFN_vkGetInstanceProcAddr> = None;
pub(crate) static mut GDPA: Option<PFN_vkGetDeviceProcAddr> = None;

fn c_name<'a>(name: PCSTR) -> Option<&'a str> {
    unsafe { CStr::from_ptr(name.as_ptr().cast()).to_str().ok() }
}

unsafe extern "system" fn zink_dev_addr(device: Device, p_name: PCSTR) -> PFN_vkVoidFunction {
    unsafe {
        let pfn = GDPA.unwrap_unchecked()(device, p_name.as_ptr().cast());
        if let Some(name) = c_name(p_name)
            && let Some(wrapped) = vk::wrap_device(name, pfn)
        {
            wrapped
        } else {
            pfn
        }
    }
}

unsafe extern "system" fn zink_inst_addr(instance: Instance, p_name: PCSTR) -> PFN_vkVoidFunction {
    unsafe {
        let pfn = GIPA.unwrap_unchecked()(instance, p_name.as_ptr().cast());
        if instance != Instance::null() {
            _ = INSTANCE.set(instance);
        }
        if let Some(name) = c_name(p_name)
            && let Some(wrapped) = vk::wrap_instance(name, pfn)
        {
            wrapped
        } else {
            pfn
        }
    }
}

unsafe extern "system" fn zink_proc_addr(hmodule: HMODULE, proc: PCSTR) -> FARPROC {
    unsafe {
        let pfn = GetProcAddress(hmodule, proc);
        match c_name(proc) {
            Some("vkGetDeviceProcAddr") => {
                GDPA = std::mem::transmute::<FARPROC, Option<PFN_vkGetDeviceProcAddr>>(pfn);
                info!("get vkGetDeviceProcAddr");
                std::mem::transmute::<*mut (), FARPROC>(zink_dev_addr as _)
            }
            Some("vkGetInstanceProcAddr") => {
                GIPA = std::mem::transmute::<FARPROC, Option<PFN_vkGetInstanceProcAddr>>(pfn);
                info!("get vkGetInstanceProcAddr");
                std::mem::transmute::<*mut (), FARPROC>(zink_inst_addr as _)
            }
            _ => pfn,
        }
    }
}

fn r10_pixel_format_descriptor(mut pfd: PIXELFORMATDESCRIPTOR) -> PIXELFORMATDESCRIPTOR {
    pfd.cColorBits = 32;
    pfd.cRedBits = 10;
    pfd.cRedShift = 0;
    pfd.cGreenBits = 10;
    pfd.cGreenShift = 10;
    pfd.cBlueBits = 10;
    pfd.cBlueShift = 20;
    pfd.cAlphaBits = 2;
    pfd.cAlphaShift = 30;
    pfd
}

fn r16_pixel_format_descriptor(mut pfd: PIXELFORMATDESCRIPTOR) -> PIXELFORMATDESCRIPTOR {
    pfd.cColorBits = 64;
    pfd.cRedBits = 16;
    pfd.cRedShift = 0;
    pfd.cGreenBits = 16;
    pfd.cGreenShift = 16;
    pfd.cBlueBits = 16;
    pfd.cBlueShift = 32;
    pfd.cAlphaBits = 16;
    pfd.cAlphaShift = 48;
    pfd
}

unsafe extern "system" fn zink_wgl_choose_pixel_format(
    hdc: HDC,
    p_pfd: *const PIXELFORMATDESCRIPTOR,
) -> i32 {
    let original = unsafe { ZINK_WGL_CHOOSE_PIXEL_FORMAT.unwrap_unchecked() };
    if let Some(overrided) = probe_swapchain().format {
        match overrided {
            ash::vk::Format::A2B10G10R10_UNORM_PACK32 => {
                let pfd = r10_pixel_format_descriptor(unsafe { *p_pfd });
                let index = unsafe { ZINK_WGL_CHOOSE_PIXEL_FORMAT.unwrap_unchecked()(hdc, &pfd) };
                if index > 0 {
                    info!("wglChoosePixelFormat forced R10G10B10A2 -> pixel format {index}");
                    index
                } else {
                    unsafe { original(hdc, p_pfd) }
                }
            }
            ash::vk::Format::R16G16B16A16_SFLOAT => {
                let pfd = r16_pixel_format_descriptor(unsafe { *p_pfd });
                let index = unsafe { ZINK_WGL_CHOOSE_PIXEL_FORMAT.unwrap_unchecked()(hdc, &pfd) };
                if index > 0 {
                    info!("wglChoosePixelFormat forced R16G16B16A16 -> pixel format {index}");
                    index
                } else {
                    unsafe { original(hdc, p_pfd) }
                }
            }
            _ => {
                warn!("Zink wglChoosePixelFormat R16 force failed, falling back to original PFD");
                unsafe { original(hdc, p_pfd) }
            }
        }
    } else {
        unsafe { original(hdc, p_pfd) }
    }
}

unsafe extern "system" fn zink_wgl_set_pixel_format(
    hdc: HDC,
    format: i32,
    p_pfd: *const PIXELFORMATDESCRIPTOR,
) -> BOOL {
    let original = unsafe { ZINK_WGL_SET_PIXEL_FORMAT.unwrap_unchecked() };
    let hwnd = unsafe { WindowFromDC(hdc) };
    info!(
        "wglSetPixelFormat hwnd={:#x} format={format}",
        hwnd.0 as usize
    );
    if let Some(overrided) = probe_swapchain().format {
        match overrided {
            ash::vk::Format::A2B10G10R10_UNORM_PACK32 => {
                let pfd = r10_pixel_format_descriptor(unsafe { *p_pfd });
                let zink = unsafe { ZINK_WGL_CHOOSE_PIXEL_FORMAT.unwrap_unchecked() };
                let index = unsafe { zink(hdc, &pfd) };
                if index > 0 {
                    info!("wglSetPixelFormat forced R10G10B10A2 -> pixel format {index}");
                    unsafe { original(hdc, index, &pfd) }
                } else {
                    unsafe { original(hdc, format, p_pfd) }
                }
            }
            ash::vk::Format::R16G16B16A16_SFLOAT => {
                let pfd = r16_pixel_format_descriptor(unsafe { *p_pfd });
                let zink = unsafe { ZINK_WGL_CHOOSE_PIXEL_FORMAT.unwrap_unchecked() };
                let index = unsafe { zink(hdc, &pfd) };
                if index > 0 {
                    info!("wglSetPixelFormat forced R16G16B16A16 -> pixel format {index}");
                    unsafe { original(hdc, index, &pfd) }
                } else {
                    unsafe { original(hdc, format, p_pfd) }
                }
            }
            _ => {
                warn!("Zink wglChoosePixelFormat R16 force failed, falling back to original PFD");
                unsafe { original(hdc, format, p_pfd) }
            }
        }
    } else {
        unsafe { original(hdc, format, p_pfd) }
    }
}

unsafe extern "system" fn zink_wgl_addr(p_name: PCSTR) -> FARPROC {
    let pfn = unsafe { WGL_GET_PROC_ADDRESS.unwrap_unchecked()(p_name) };
    if let Some("wglChoosePixelFormatARB") = c_name(p_name) {
        let _ = WGL_CHOOSE_PIXEL_FORMAT_ARB
            .set(unsafe { transmute::<FARPROC, WglChoosePixelFormatArbFn>(pfn) });
        info!("resolved wglChoosePixelFormatARB through Zink WGL hook");
        unsafe { transmute::<WglChoosePixelFormatArbFn, FARPROC>(wgl_choose_pixel_format_arb) }
    } else {
        pfn
    }
}

fn formatter(
    writer: &mut dyn std::io::Write,
    _: &mut DeferredNow,
    record: &Record,
) -> std::io::Result<()> {
    write!(
        writer,
        "{} [{}] {}",
        record.level(),
        record.target(),
        record.args()
    )
}

extern "system" fn setup(_: *mut c_void) -> u32 {
    std::panic::set_hook(Box::new(|panic_info| error!("{panic_info}")));
    _ = LOGGER_HANDLE.set(
        Logger::with(LevelFilter::from(CONFIG.log_level))
            .format(formatter)
            .write_mode(WriteMode::Async)
            .log_to_stdout()
            .start()
            .expect("unable to setup logger"),
    );

    info!(
        "Attempting to load config from working directory: {}",
        std::env::current_dir().map_or_else(
            |error| format!("unknown, err: {error}"),
            |path| path.display().to_string()
        )
    );
    match CONFIG.source {
        ConfigSource::Success => info!("Config loaded!"),
        ConfigSource::NoParse(ref error) => {
            warn!("Unable to parse config: {error}, using default values")
        }
        ConfigSource::NoFile => info!("Config file not found, using default values"),
    }
    info!(
        "effective min_image_count={}, max_frame_latency={}, profile={}",
        configured_min_image_count(),
        configured_max_frame_latency(),
        CONFIG.profile
    );

    info!("attempting to load zink opengl32.dll");
    let mut session = neohook::TransactionCore::begin();
    if let Ok(handle) = unsafe { GetModuleHandleW(w!("opengl32.dll")) } {
        unsafe {
            WGL_GET_PROC_ADDRESS =
                GetProcAddress(handle, s!("wglGetProcAddress")).map(|p| transmute(p));
            ZINK_WGL_CHOOSE_PIXEL_FORMAT =
                GetProcAddress(handle, s!("wglChoosePixelFormat")).map(|p| transmute(p));
            ZINK_WGL_SET_PIXEL_FORMAT =
                GetProcAddress(handle, s!("wglSetPixelFormat")).map(|p| transmute(p));
        };
        _ = session
            .attach_iat(
                handle.0,
                "kernel32.dll",
                "GetProcAddress",
                zink_proc_addr as _,
            )
            .inspect_err(|error| error!("hook failed: {error:?}"));
        _ = session.attach_eat(handle.0, "wglGetProcAddress", zink_wgl_addr as _);
        _ = session.attach_eat(
            handle.0,
            "wglChoosePixelFormat",
            zink_wgl_choose_pixel_format as _,
        );
        _ = session.attach_eat(
            handle.0,
            "wglSetPixelFormat",
            zink_wgl_set_pixel_format as _,
        );
        std::mem::forget(session.commit());
        0
    } else {
        error!("opengl32.dll not found");
        1
    }
}

unsafe extern "system" fn spawn(r#fn: *mut ()) -> i32 {
    let mut handle = Owned::<HANDLE>::default();
    unsafe {
        _ = NtCreateThreadEx(
            &mut *handle,
            THREAD_ALL_ACCESS,
            core::ptr::null_mut(),
            GetCurrentProcess(),
            r#fn,
            if r#fn == spawn as _ {
                setup as _
            } else {
                core::ptr::null_mut()
            },
            if r#fn == spawn as _ { 0x2 } else { 0 }, // 2 = THREAD_CREATE_FLAGS_SKIP_THREAD_ATTACH
            0,
            0,
            0,
            core::ptr::null_mut(),
        );
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, _: *mut c_void) -> BOOL {
    match reason {
        1 => unsafe {
            spawn(spawn as _);
            DisableThreadLibraryCalls(hinst.into()).is_ok().into()
        },
        _ => TRUE,
    }
}

# Zink DXGI Trap

English | [中文](./readme_zh-Hans.md)

`zink_dxgi_trap` is a Mesa Zink WGL compatibility module for Windows x64. It replaces the Vulkan WSI used by Zink, handing swapchain creation over to D3D12/DXGI, then importing the DXGI backbuffer into Vulkan as external memory. This allows Special K's DXGI-side features—OSD, HDR/color depth overrides, resolution and frame latency control—to act on Zink's frames.

This project is not a Khronos Vulkan layer, nor does it include a DLL injector. It relies on an external launcher to load it in a specific order, and only implements the subset of WSI used by the current Zink path.

## Project Status

This is a hobby and research implementation. The core functionality is largely complete, but development is currently on hold and future updates are not guaranteed.

In Minecraft 1.8.9 testing, with the frame rate uncapped, NVIDIA's native DXGI swapchain path and Special K's new D3D12 Vulkan→DXGI swapchain support were slightly faster than this module. The main remaining value of this module is for overlays that directly rewrite the underlying swapchain format, such as Special K's `Force10bpcSDR`: SK's native D3D12/Vulkan path does not adapt the pixel format for these overrides and shows color corruption. When that format adaptation is not needed, prefer SK's built-in D3D12 Vulkan swapchain support.

One experiment is recorded here as well: the relay's timeline signal was appended to the application's `vkQueueSubmit` so D3D12 could wait directly for the application queue. Even after adding the required present-semaphore consumption, this was still slower than the private relay queue and produced periodic low-frame-rate periods, so it is not part of the default implementation.

## Purpose

On Windows, Mesa Zink presents frames from `opengl32.dll` through the native Vulkan WSI by default. Special K hooks swapchain creation and Present calls at the DXGI layer, so on this native Vulkan path, SK's swapchain wrapping and HDR overrides typically cannot see Zink's output.

This module provides a replacement implementation at Zink's Vulkan entry points. Zink still creates Vulkan devices, queues, and command submissions as usual; the layer is responsible for mapping a fake `VkSurfaceKHR`/`VkSwapchainKHR` to a real DXGI flip-model swapchain. Once the DXGI swapchain is created, SK can modify the format, size, and present parameters after CreateSwapChainForHwnd returns, and the layer synchronizes the modified results back to Zink's pixel format selection and capabilities.

It currently targets the Zink WGL path used by Minecraft, with development references drawn from the Zink + Special K combination in LWJGL2 (pre-1.12) and LWJGL3/GLFW (1.13+) versions of Minecraft.

## How It Works: Diverting WSI to DXGI

```text
Mesa Zink
  -> hooked vkGetInstanceProcAddr / vkGetDeviceProcAddr
  -> fake VkSurfaceKHR / VkSwapchainKHR wrappers
  -> D3D12 device + IDXGISwapChain3
  -> Special K's DXGI wrapping and overlays
  -> DXGI / DWM
```

### Entry Points and Hooks

After loading, the module saves the original function addresses from Zink's `opengl32.dll`, then installs two categories of entry points.

One is the `kernel32.dll!GetProcAddress` imported by Zink. The layer intercepts queries for `vkGetInstanceProcAddr` and `vkGetDeviceProcAddr`, returning its own device, queue, submission, and WSI wrapper functions. `vkQueueSubmit`, `vkQueueSubmit2`, and `vkDestroySemaphore` are also wrapped.

The other category is the WGL entry points exported by Zink: `wglGetProcAddress`, `wglChoosePixelFormat`, and `wglSetPixelFormat`. The `wglGetProcAddress` wrapper returns the layer's own ARB selection function when the application resolves `wglChoosePixelFormatARB`. Pixel format queries and settings remain on Zink's own implementation; GDI32's intermediate exports are not hooked.

### Fake Surface and Swapchain

The layer does not create real Vulkan surfaces or swapchains. `vkCreateWin32SurfaceKHR` only records the HWND and returns a fake handle starting at `0x2000_0000_0000`; `vkCreateSwapchainKHR` likewise returns a fake handle.

`vkGetPhysicalDeviceSurfaceSupportKHR` reports that graphics queues support the surface. `vkGetPhysicalDeviceSurfaceCapabilitiesKHR` returns dimensions that prefer the actual size probed once, falling back to the current window client area. The current `surfaceFormats` reports `B8G8R8A8_UNORM`, `A2B10G10R10_UNORM_PACK32`, and `R16G16B16A16_SFLOAT`, all with `SRGB_NONLINEAR` color space. HDR color spaces are not yet probed from or forwarded to DXGI.

`vkCreateSwapchainKHR` selects the DXGI adapter by the Vulkan physical device's LUID, creates a D3D12 device and direct queue, and calls `IDXGIFactory4::CreateSwapChainForHwnd`. The swapchain uses `DXGI_SWAP_EFFECT_FLIP_DISCARD`, `B8G8R8A8_UNORM`, `DXGI_SCALING_NONE`, `ALPHA_MODE_IGNORE`, and `FRAME_LATENCY_WAITABLE_OBJECT`. Each backbuffer is obtained via `GetBuffer`, then a shared handle is created via `CreateSharedHandle` and imported as a `VkImage` with `D3D12_RESOURCE_BIT` and dedicated allocation, returned directly to Zink. Pixel data does not go through a CPU copy.

After swapchain creation, `GetDesc1` is used again to check the actual format, dimensions, and buffer count. If SK or another hook has rewritten the requested values, the layer returns an explicit error rather than importing mismatched resources.

### Present Modes

`vkGetPhysicalDeviceSurfacePresentModesKHR` reports `FIFO` and, when DXGI tearing is available, `IMMEDIATE`. The mapping to DXGI is as follows:

| Vulkan Mode | DXGI Behavior |
| --- | --- |
| `FIFO` | `Present(1, 0)` |
| `IMMEDIATE` | `Present(0, DXGI_PRESENT_ALLOW_TEARING)`, with `ALLOW_TEARING` at swapchain creation |

`MAILBOX` has been removed. The DXGI flip model cannot guarantee the old-frame discard semantics required by Vulkan `MAILBOX`; the former `Present(0, 0)` mapping was only an approximation, so the mode is no longer reported. `FIFO_RELAXED` and `FIFO_LATEST_READY` are not implemented either.

Mesa's environment variable `MESA_VK_WSI_PRESENT_MODE` can also be used to override the requested present mode (if a suitable patch is applied). The currently supported values are `fifo` and `immediate`; other values are rejected by the WSI mode check, and if `MAILBOX` is still requested, swapchain creation returns an unsupported-mode error.

### Special K Format and Resolution Overrides

SK may change `BGRA8` to 10bpc `R10G10B10A2_UNORM` or 16bpc `R16G16B16A16_FLOAT` inside `CreateSwapChainForHwnd`, and may also change the window size to the monitor's native resolution. WGL pixel format selection happens before the real Vulkan device is established, so the layer first probes SK's actual behavior with a temporary swapchain.

`dxgi::probe_swapchain()` creates a non-dummy window with message window class `ZinkDXGIProbe` and requests a swapchain with `114x514`, BGRA8 as the baseline. If `STATE` already has a Vulkan device record, the probe selects the DXGI adapter via the physical device's LUID; otherwise it falls back to the first adapter. The probe result is stored in `SwapchainProbe`:

```rust
struct SwapchainProbe {
    dimension: Option<Extent2D>,
    format: Option<vk::Format>,
}
```

A field is `Some`only when the actual value differs from the requested value. If no override is detected, dimensions continue to use the live `GetClientRect` result, and the format is handled as originally requested. When an override is detected, `currentExtent` uses the actual dimensions, and the WGL choose/set entry points require Zink to provide the corresponding R10 or R16F pixel format:

| Actual DXGI Format | Vulkan Format | WGL Pixel Format |
| --- | --- | --- |
| `B8G8R8A8_UNORM` | `B8G8R8A8_UNORM` | Original BGRA8 flow |
| `R10G10B10A2_UNORM` | `A2B10G10R10_UNORM_PACK32` | R/G/B 10-bit, alpha 2-bit, `WGL_TYPE_RGBA_ARB` |
| `R16G16B16A16_FLOAT` | `R16G16B16A16_SFLOAT` | R/G/B/A 16-bit each, `WGL_TYPE_RGBA_FLOAT_ARB` |

The probe result is saved once by `WINDOW_PROBE` and is not repeated within the process. If SK's HDR, 10bpc, or resolution overrides change during runtime, the game must be restarted to obtain consistent results again.

### Acquire, Present, and Cross-Queue Synchronization

`vkAcquireNextImageKHR` first waits on the DXGI waitable object, then reads the current backbuffer index. Each `BackendSwapchain` has an `acquired` field of type `CachePadded<AtomicU32>`, with `u32::MAX` indicating that no image is currently pending presentation. After a successful acquire, the index is recorded; present validates the index and clears it.

Present does not wait on the CPU for rendering to complete. The layer puts the application's binary wait semaphores directly into a `vkQueueSubmit` with `commandBufferCount = 0` and signals the shared Vulkan timeline semaphore in the same submission. That semaphore is imported as a D3D12 fence via a shared handle. The D3D12 queue then waits on this timeline and calls DXGI `Present` once the value arrives. There is no anchor command, command pool, slot, or per-frame fence. Wait stage masks use `TOP_OF_PIPE`, and the stage and value arrays for up to 8 wait semaphores live on the stack; larger counts fall back to `Vec`.

The relay prefers a private queue added while `vkCreateDevice` is called. Before creating the device, the layer queries queue family properties: it first tries a free queue in family 0, then a graphics, compute, or transfer family with capacity. If necessary it adds a queue create info for a family the application did not request. Extending an existing family copies the whole `pQueueCreateInfos` array and appends one priority to the corresponding `pQueuePriorities` array. If the modified device creation fails, it retries once with the original create info; if no family is available, it falls back to the shared family 0 graphics queue. On success the private queue is obtained through the original `vkGetDeviceQueue`, stored in the `DeviceRecord` instead of the application's queue table.

With a private relay queue active, the layer's `vkQueueSubmit` and `vkQueueSubmit2` wrappers no longer take `queue_lock` for the application's own queues; the application remains responsible for Vulkan's external synchronization of its queues. The shared-queue fallback keeps the original queue lock. Private relay acquire signals, present timelines, and idle waits are serialized only by the exclusive `RELAY` mutex and do not take an extra per-queue lock; the shared-queue fallback takes `queue_lock` before `RELAY`.

The virtual acquire-semaphore path is retained as an experiment controlled by `VIRTUAL_ACQUIRE_ENABLED`, which currently defaults to `false`: every acquire semaphore is signaled through the relay and the application's wait lists are not filtered. When enabled, acquire semaphores whose CPU readiness is guaranteed by the DXGI waitable are marked and filtered out of application `vkQueueSubmit` wait lists; the virtual table has 8 slots, and acquires with independent fences, unsuitable semaphores, or a full table fall back to real relay signals. For common calls (up to 4 submits and up to 8 wait semaphores per submit), the filtered `SubmitInfo` array is built in stack arrays; larger calls fall back to `Vec` allocations.

When rebuilding with `oldSwapchain`, the layer waits for the relay to go idle and destroys the old DXGI swapchain, then places the old Vulkan handle into  `retired_swapchains`. Subsequent acquire/present on that handle returns `OUT_OF_DATE` until `vkDestroySwapchainKHR` cleans it up.

### State and Locks

The global `STATE` uses `RwLock<WsiState>`. Devices, queues, surfaces, swapchains, and retired handles are stored in `FxHashMap`/`FxHashSet` respectively; read/write lock guards only cover table lookups or updates and never span waitable waits, D3D12 `Wait` or `Present`.

The DXGI backend also has two `RwLock<FxHashMap<..., Arc<...>>>` tables, `CONTEXTS` and `SWAPCHAINS`. Acquire and present obtain an `Arc<BackendSwapchain>`once at the start of the operation, then release the map read lock; this `Arc` keeps the underlying resources alive until the operation completes. The `acquisition` field also lives in this `BackendSwapchain`.

`QUEUE_LOCKS` uses a read fast path: existing queue locks only take a read lock, upgrading to a write lock only when creating a lock for a new queue for the first time. In the shared-queue fallback, the per-queue submission lock keeps application submissions and relay submissions from concurrently calling the same `VkQueue`; the private-queue path relies only on the exclusive `RELAY` `Mutex`. `RELAY` itself still needs that mutex because its `last_timeline` and queue submissions need serialization.

## Configuration

The configuration file is `zink_config.toml` in the working directory, not the DLL directory. For Minecraft, the working directory is typically `versions\<版本号>` (version isolation) or `.minecraft\` (no version isolation). If the file does not exist, fails to parse, or omits a field, defaults are used.

```toml
# Trace, Debug, Info, Warn, Error, Never
log_level = "Info"

# Swapchain backbuffer count, clamped to 2..=16, default 2
min_image_count = 2

# DXGI maximum frame latency, clamped to 1..=16, default 1
max_frame_latency = 1

# When enabled, logs average stage timings every 600 successful Presents
profile = false
```

`log_level` defaults to `Info`. Logs are written only to stdout, received by the launcher or terminal; the layer does not create log files. `min_image_count` is passed to the DXGI swapchain's `BufferCount`, and `max_frame_latency` is set via `SetMaximumFrameLatency`.

### Profiling Data

When `profile = true`, every 600 successful Presents emits a log line with target `zink_dxgi_trap::profile`:

```text
frames=600 fps=... acquire.wait=...us acquire.signal=...us present.relay=...us d3d12.wait_call=...us dxgi.present=...us
```

`acquire.wait` is the time spent waiting on the DXGI waitable, `acquire.signal` is the relay signal time for the acquire semaphore, `present.relay` is the Vulkan relay submission time, `d3d12.wait_call` is the D3D12 queue Wait call time, and `dxgi.present` is the DXGI Present call time. When `profile=false`, `Instant` is not sampled and these atomic counters are not accumulated.

## Building and Loading

The project uses Rust 2024 edition and targets Windows x64:

```powershell
cargo build --release
```

The output is `target\release\zink_dxgi_trap.dll`. The project itself does not include an injector; use [`java_module_booter`](https://github.com/Litttlefish/java_module_booter) module booting or another injection method that can load the DLL at the right time.

Load order matters. `zink_dxgi_trap.dll` must run after Zink's `opengl32.dll` has been loaded and before the game creates the Vulkan device and GL context. The layer looks up the entry points to replace from the current process's `opengl32.dll` export table and import table.

Simply registering this DLL as a normal Vulkan layer in the registry or `VK_LAYER_PATH` will not work; it has no layer manifest and is not loaded via `vkNegotiateLoaderLayerInterfaceVersion`.

### Special K Settings

When using Special K, the currently workable configuration is to disable SK's OpenGL/Vulkan hooks and the NVIDIA Vulkan Bridge:

```ini
[API.Hook]
OpenGL=false
Vulkan=false

[NVIDIA.API]
EnableVulkanBridge=-1
```

SK's 10bpc SDR override can be enabled via `[Display.Output] Force10bpcSDR=true`.

Older Minecraft versions may destroy and recreate the window and GL context when using built-in fullscreen at startup, triggering `No OpenGL context found in the current thread`. When debugging this module, start from windowed mode first.

## Logs and Troubleshooting

On a normal startup, first confirm the following log line:

```text
effective min_image_count=2, max_frame_latency=1, profile=false, virtual_acquire=false
```

You should then see Zink's device, queue, and WSI logs. When the real swapchain is created, the format, color space, range, mode, and physical dimensions of `vkCreateSwapchainKHR` are logged; on success, `vkCreateSwapchainKHR created swapchain=...`is output. If SK changes the pixel format to R10 or R16F, the WGL entry points output `wglChoosePixelFormat forced ...` and `wglSetPixelFormat forced ...`.

Common failure messages:

- `opengl32.dll not found`: The module was not loaded after Zink's `opengl32.dll`.
- `VK_ERROR_INITIALIZATION_FAILED`: Possibly a D3D12 device, swapchain, or image import failure, or SK's modified `GetDesc1` does not match the request.
- `swapchain was modified`: The swapchain request does not match the actual backbuffer, usually due to a mismatch between the probe result and the actual window, or a change in SK settings.
- `Zink wglChoosePixelFormat force ... failed`: Zink did not accept the forcibly constructed pixel format description; check the probed format against the PFD fields.
- `vkAcquireNextImageKHR relay failed` or `vkQueuePresentKHR relay failed`: Vulkan relay initialization or submission failed, usually related to queue, timeline semaphore, or fence import.

## Known Limitations

- Only covers the small set of Vulkan functions actually used by the current Zink WGL path. It does not have complete swapchain image synchronization, queries, layer interfaces, or all present modes.
- A single `vkQueuePresentKHR` supports only one swapchain. The relay is a process-wide singleton and uses the first `VkDevice` record with a private relay queue. Multi-surface, multi-window, and multi-device concurrent scenarios are not fully supported.
- Probing is performed once per process via a temporary window. If SK's format, HDR, or size overrides change during process runtime, the layer does not re-probe.
- `surfaceFormats` now lists R16F, but all formats use `SRGB_NONLINEAR`; scRGB/HDR10 and other HDR color spaces are not probed from or forwarded to DXGI. The R16F WGL and DXGI mapping exists, but full 16-bit HDR output has not been verified.
- Only `FIFO` and `IMMEDIATE` are supported. `MAILBOX` was removed because the DXGI flip model cannot reliably implement its old-frame discard semantics. `IMMEDIATE` depends on DXGI tearing support.
- The `vkQueueSubmit2` wrapper does not filter virtual acquire semaphores. This does not affect the current default because `VIRTUAL_ACQUIRE_ENABLED` is off. If the virtual path is re-enabled and Zink moves to submit2, acquire waits will need to be re-examined.
- A private relay queue depends on rewriting the `vkCreateDevice` queue create info and on driver support. If the modified creation fails, no family has spare capacity, or the private queue cannot be retrieved, the layer falls back to the shared graphics queue and keeps `queue_lock`. For long stalls, check the wait stages via `profile` and look for `vkCreateDevice: private relay queue` or `relay queue fallback` in the log.

## Structure

The current source is divided into three modules by responsibility:

- `src/lib.rs`: Module entry, configuration, logging, fake handle allocation, Vulkan resolution entry points, and WGL pixel format hooks.
- `src/vk.rs`: Vulkan device, queue, fake surface/swapchain WSI wrappers, acquire/present, relay, and submission synchronization.
- `src/dxgi.rs`: DXGI adapter and swapchain, D3D12 device, backbuffer external memory import, waitable, timeline fence, and Present.

## Disclaimer

This project is an experimental compatibility implementation, intended only for learning, debugging, and research on specific Minecraft, Mesa Zink, and Special K combinations. It depends on undocumented Zink export details, DXGI/D3D12 driver behavior, and Special K's hook order; updates to any component may break compatibility. Evaluate anti-cheat, stability, and data risks yourself before using it in games or online environments.

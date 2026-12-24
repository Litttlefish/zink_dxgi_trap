# Zink DXGI Trap

[English](./readme.md) | 中文

`zink_dxgi_trap` 是一个面向 Windows x64 的 Mesa Zink WGL 兼容模块。它替换 Zink 使用的 Vulkan WSI，把交换链交给 D3D12/DXGI 创建，再把 DXGI backbuffer 作为外部内存导入 Vulkan。这样 Special K 的OSD、HDR/色深覆盖、分辨率和帧延迟控制等 DXGI 侧功能可以作用在 Zink 的帧上。

这个项目不是 Khronos Vulkan layer，也不包含 DLL 注入器。它依赖外部启动器按特定顺序加载，并只实现了当前 Zink 路径用到的 WSI 子集。

## 项目状态

本项目定位为兴趣和研究性质的实验实现。当前核心功能已基本完成，开发暂缓，后续更新不作保证。

在 Minecraft 1.8.9 的实测中，解除帧率限制后，NVIDIA 原生 DXGI 交换链路径以及 Special K 新增的 D3D12 Vulkan→DXGI 交换链支持，性能都略高于本模块。本模块的价值主要在于 Special K 会直接改写底层交换链格式的情况，例如 `Force10bpcSDR`：SK 的原生 D3D12/Vulkan 路径没有对应的像素格式适配，开启这类覆盖会出现颜色异常。若不需要这种格式适配，优先使用 SK 自带的 D3D12 Vulkan 交换链支持即可。

这里也记录了实验结论：曾尝试把 relay 的 timeline signal 追加进应用的 `vkQueueSubmit`，让 D3D12 直接等待应用队列的完成。该方案在补齐 present semaphore 消费后，性能仍低于私有 relay 队列，并出现周期性低帧，因此没有保留在默认实现中。

## 目的

在 Windows 上，Mesa Zink 默认通过 Vulkan WSI 呈现 `opengl32.dll` 的帧。Special K 在 DXGI 层钩住创建交换链和 Present 的调用，因此这条原生 Vulkan 路径上，SK 的交换链包装与 HDR 覆盖通常看不到 Zink 的输出。

本模块在 Zink 的 Vulkan 入口上做一层替代实现。Zink 仍然按原样创建 Vulkan 设备、队列和命令提交，层负责把一个假的 `VkSurfaceKHR`/`VkSwapchainKHR` 映射到真实的 DXGI 翻转模型交换链。DXGI 交换链一旦创建，SK 就能在 `CreateSwapChainForHwnd` 返回后修改格式、尺寸和呈现参数，层再把修改后的结果同步给 Zink 的像素格式选择和 capabilities。

当前主要面向 Minecraft 使用的 Zink WGL 路径，开发过程中的实例参考来自 LWJGL2 (1.12以下) 和 LWJGL3/GLFW (1.13以上) 版 Minecraft 的 Zink + Special K 组合。

## 工作原理：把 WSI 拐到 DXGI 上

```text
Mesa Zink
  -> 被 hook 的 vkGetInstanceProcAddr / vkGetDeviceProcAddr
  -> 假的 VkSurfaceKHR / VkSwapchainKHR 包装
  -> D3D12 设备 + IDXGISwapChain3
  -> Special K 的 DXGI 包装与覆盖
  -> DXGI / DWM
```

### 入口与 Hook

模块加载后从 Zink 的 `opengl32.dll` 保存原始函数地址，然后安装两类入口。

一类是 Zink 导入的 `kernel32.dll!GetProcAddress`。层截获其中对 `vkGetInstanceProcAddr` 和 `vkGetDeviceProcAddr` 的查询，返回自己的设备、队列、提交和 WSI 包装函数。`vkQueueSubmit`、`vkQueueSubmit2` 和 `vkDestroySemaphore` 也会被包装。

另一类是 Zink 导出的 WGL 入口：`wglGetProcAddress`、`wglChoosePixelFormat` 和 `wglSetPixelFormat`。`wglGetProcAddress` 的包装在应用解析 `wglChoosePixelFormatARB` 时返回层自己的 ARB 选择函数。像素格式查询与设置都留在 Zink 自己的实现上，GDI32 的中间导出不参与 hook。

### 假的 Surface 与 Swapchain

层不创建真实的 Vulkan surface 或 swapchain。`vkCreateWin32SurfaceKHR` 只记录 HWND，并返回一个以 `0x2000_0000_0000` 起始的假句柄；`vkCreateSwapchainKHR` 同样返回假句柄。

`vkGetPhysicalDeviceSurfaceSupportKHR` 报告图形队列支持该表面。`vkGetPhysicalDeviceSurfaceCapabilitiesKHR` 返回的尺寸优先采用一次性探测到的实际尺寸，否则采用当前窗口客户区。当前 `surfaceFormats` 报告 `B8G8R8A8_UNORM`、`A2B10G10R10_UNORM_PACK32` 和 `R16G16B16A16_SFLOAT`，颜色空间都是 `SRGB_NONLINEAR`；HDR 颜色空间仍未从 DXGI 探测或传递。

`vkCreateSwapchainKHR` 按 Vulkan physical device 的 LUID 选择 DXGI 适配器，创建 D3D12 设备和 direct queue，并调用 `IDXGIFactory4::CreateSwapChainForHwnd`。交换链使用 `DXGI_SWAP_EFFECT_FLIP_DISCARD`、`B8G8R8A8_UNORM`、`DXGI_SCALING_NONE`、`ALPHA_MODE_IGNORE` 和 `FRAME_LATENCY_WAITABLE_OBJECT`。每个 backbuffer 通过 `GetBuffer` 取得，再经 `CreateSharedHandle` 创建共享句柄，导入为带 `D3D12_RESOURCE_BIT` 和 dedicated allocation 的 `VkImage`，直接返回给 Zink。像素数据不经过 CPU 复制。

交换链创建后会再用 `GetDesc1` 检查实际的格式、尺寸和 buffer 数量。如果 SK 或其他钩子改写了请求值，层返回明确的错误，而不是导入尺寸或格式不匹配的资源。

### 呈现模式

`vkGetPhysicalDeviceSurfacePresentModesKHR` 报告 `FIFO`，以及在 DXGI tearing 可用时的 `IMMEDIATE`。到 DXGI 的映射如下：

| Vulkan 模式 | DXGI 行为 |
| --- | --- |
| `FIFO` | `Present(1, 0)` |
| `IMMEDIATE` | `Present(0, DXGI_PRESENT_ALLOW_TEARING)`，创建交换链时带 `ALLOW_TEARING` |

`MAILBOX` 已经移除。DXGI flip model 无法保证 Vulkan `MAILBOX` 要求的旧帧丢弃语义，原先的 `Present(0, 0)` 只能做到近似，因此不再报告该模式。`FIFO_RELAXED` 和 `FIFO_LATEST_READY` 也没有实现。

也可以使用 Mesa 的环境变量 `MESA_VK_WSI_PRESENT_MODE` 改写请求的呈现模式（如果有适配补丁的话）。当前层支持的取值是 `fifo`、`immediate`；其他取值会在 WSI 的模式检查中被拒绝，若最终仍请求 `MAILBOX`，交换链创建会返回不支持的错误。

### Special K 的格式与分辨率覆盖

SK 可能在 `CreateSwapChainForHwnd` 内把 `BGRA8` 改成 10bpc 的 `R10G10B10A2_UNORM` 或 16bpc 的 `R16G16B16A16_FLOAT`，也可能把窗口尺寸改成显示器原生分辨率。WGL 的像素格式选择发生在真正的 Vulkan 设备建立之前，因此层先用一个临时交换链探测 SK 的实际行为。

`dxgi::probe_swapchain()` 创建一个消息窗口类为 `ZinkDXGIProbe` 的非 dummy 窗口，以 `114x514` (意味深)、BGRA8 为基准请求交换链。如果当前 `STATE` 中已经有 Vulkan 设备记录，探测会通过 physical device 的 LUID 选 DXGI 适配器；没有记录时退回第一个适配器。探测结果保存在 `SwapchainProbe` 中：

```rust
struct SwapchainProbe {
    dimension: Option<Extent2D>,
    format: Option<vk::Format>,
}
```

只有实际值与请求值不同时对应字段才是 `Some`。如果没有检测到覆盖，尺寸继续使用实时 `GetClientRect` 的结果，格式按原请求处理。检测到覆盖时，`currentExtent` 使用实际尺寸，WGL 的 choose/set 入口则要求 Zink 提供对应的 R10 或 R16F 像素格式：

| 实际 DXGI 格式 | Vulkan 格式 | WGL 像素格式 |
| --- | --- | --- |
| `B8G8R8A8_UNORM` | `B8G8R8A8_UNORM` | 原始 BGRA8 流程 |
| `R10G10B10A2_UNORM` | `A2B10G10R10_UNORM_PACK32` | R/G/B 10 位、alpha 2 位，`WGL_TYPE_RGBA_ARB` |
| `R16G16B16A16_FLOAT` | `R16G16B16A16_SFLOAT` | R/G/B/A 各 16 位，`WGL_TYPE_RGBA_FLOAT_ARB` |

探测结果由 `WINDOW_PROBE` 保存一次，进程内不会重复探测。SK 的 HDR、10bpc 或分辨率覆盖如果在运行期间改变，需要重启游戏才能重新得到一致结果。

### Acquire、Present 与跨队列同步

`vkAcquireNextImageKHR` 先等待 DXGI waitable 对象，再读取当前 backbuffer 索引。每个 `BackendSwapchain` 有 `CachePadded<AtomicU32>` 类型的 `acquired`，以 `u32::MAX` 表示当前没有待展示图像。acquire 成功后记录索引，present 校验索引并清除。

Present 不在 CPU 上等待渲染完成。层把应用提交的二进制 wait semaphore 直接放进一个 `commandBufferCount = 0` 的 `vkQueueSubmit`，并在同一提交中 signal 共享的 Vulkan timeline semaphore。该 semaphore 通过共享句柄导入为 D3D12 fence，D3D12 队列随后等待这个 timeline，值到达后调用 DXGI `Present`。这里没有锚点命令、command pool、槽位或逐帧 fence。等待 stage mask 使用 `TOP_OF_PIPE`，前 8 个 wait semaphore 对应的 stage 和值数组放在栈上，超过后才退回 `Vec`。

relay 优先使用 `vkCreateDevice` 时额外创建的私有队列。创建前会查询 queue family 属性，先尝试 family 0 的空闲 queue，再尝试有 graphics、compute 或 transfer 能力且还有空位的其它 family；必要时给一个原本未请求的 family 新增 queue create info。扩展已有 family 时会复制整个 `pQueueCreateInfos` 数组，并把对应的 `pQueuePriorities` 数组加长一个元素。修改后的 `vkCreateDevice` 失败会用原始 create info 重试一次；找不到可用队列 family 时回退到共享的 family 0 graphics queue。成功创建后通过原始 `vkGetDeviceQueue` 取回私有队列，不把它记录进应用的队列表，而是存入对应的 `DeviceRecord`。

私有 relay 启用时，应用自己的 `vkQueueSubmit` 和 `vkQueueSubmit2` 不再获取层内 `queue_lock`，Vulkan 对应用队列的外部同步要求仍由应用负责；共享队列回退时仍保留原来的队列锁。私有 relay 的 acquire signal、present timeline 和 idle 等待只由 `RELAY` 的独占 `Mutex` 串行，不再为私有队列取额外的每队列锁；共享队列回退时才按 `queue_lock` 再 `RELAY` 的顺序取锁。

代码中保留了 acquire 虚拟 semaphore 的实验路径，由 `VIRTUAL_ACQUIRE_ENABLED` 控制；当前默认值是 `false`，即 acquire semaphore 都通过 relay 真实 signal，应用的 wait 列表不作虚拟过滤。开启该开关后，CPU 就绪状态由 DXGI waitable 保证的 acquire semaphore 会被标记，并在应用 `vkQueueSubmit` 时从 wait 列表过滤掉；虚拟表有 8 个槽，带独立 fence、不适合虚拟化或表已满时会退回真实的 relay signal。过滤后的 `SubmitInfo` 在常见负载下（最多 4 个 submit、每个最多 8 个 wait semaphore）使用栈数组构造，超过容量才退回 `Vec` 分配。

`oldSwapchain` 重建时，层等待 relay 空闲并销毁旧 DXGI 交换链，然后把旧 Vulkan 句柄放进 `retired_swapchains`。此后对这个句柄的 acquire/present 返回 `OUT_OF_DATE`，直到 `vkDestroySwapchainKHR` 清理。

### 状态与锁

全局 `STATE` 使用 `RwLock<WsiState>`。设备、队列、表面、交换链和 retired 句柄分别存放在 `FxHashMap`/`FxHashSet` 中，读写锁的 guard 只覆盖表查询或更新，不跨越 waitable 等待、D3D12 `Wait` 或 `Present`。

DXGI 后端还有 `CONTEXTS` 和 `SWAPCHAINS` 两张 `RwLock<FxHashMap<..., Arc<...>>>` 表。acquire 和 present 在操作开始时取得一次 `Arc<BackendSwapchain>`，随后释放 map 的读锁；这个 `Arc` 在操作完成前保持底层资源存活。`acquisition` 字段也位于这个 `BackendSwapchain` 中。

`QUEUE_LOCKS` 使用读快路径：已存在的队列锁只取读锁，第一次为新队列创建锁时才升级为写锁。共享队列回退时，每个队列的提交锁保证应用提交与 relay 提交不会在同一 `VkQueue` 上并发调用；私有队列路径只依赖 `RELAY` 的独占 `Mutex`。`RELAY` 本身仍需要该互斥量，因为 `last_timeline` 和队列提交需要串行。

## 配置

配置文件为工作目录下的 `zink_config.toml`，不是 DLL 所在目录。对于 Minecraft，工作目录通常是 `versions\<版本号>`（版本隔离）或 `.minecraft\`（无版本隔离）。文件不存在、解析失败或没有指定某个字段时使用默认值。

```toml
# Trace, Debug, Info, Warn, Error, Never
log_level = "Info"

# 交换链 backbuffer 数量，限制在 2..=16，默认 2
min_image_count = 2

# DXGI 最大帧延迟，限制在 1..=16，默认 1
max_frame_latency = 1

# 打开后每 600 次成功 Present 输出一次各阶段平均耗时
profile = false
```

`log_level` 默认是 `Info`。日志只输出到标准输出，由启动器或终端接收；层不创建日志文件。`min_image_count` 会传给 DXGI 交换链的 `BufferCount`，`max_frame_latency` 会通过 `SetMaximumFrameLatency` 设置。

### 性能数据

`profile = true` 时，每 600 次成功 Present 会输出一条 target 为 `zink_dxgi_trap::profile` 的日志：

```text
frames=600 fps=... acquire.wait=...us acquire.signal=...us present.relay=...us d3d12.wait_call=...us dxgi.present=...us
```

其中 `acquire.wait` 是等待 DXGI waitable 的时间，`acquire.signal` 是 acquire semaphore 的 relay 信号时间，`present.relay` 是 Vulkan relay 提交时间，`d3d12.wait_call` 是 D3D12 队列 Wait 调用时间，`dxgi.present` 是 DXGI Present 调用时间。`profile=false` 时不采样 `Instant`，也不累加这些原子计数。

## 构建与加载

项目使用 Rust 2024 edition，目标为 Windows x64：

```powershell
cargo build --release --offline
```

产物是 `target\release\zink_dxgi_trap.dll`。项目自身不包含注入器，需要用 [`java_module_booter`](https://github.com/Litttlefish/java_module_booter) 模块启动或其他能在指定时机加载 DLL 的注入方式。

加载顺序很重要。`zink_dxgi_trap.dll` 必须在 Zink 的 `opengl32.dll` 已经加载之后、游戏创建 Vulkan 设备和 GL 上下文之前运行。层会从当前进程的 `opengl32.dll` 导出表和导入表中查找需要替换的入口。

仅把本 DLL 作为普通 Vulkan layer 写入注册表或 `VK_LAYER_PATH` 不会生效，它没有 layer manifest，也不通过 `vkNegotiateLoaderLayerInterfaceVersion` 加载。

### Special K 设置

使用 Special K 时，当前可行的配置是关闭 SK 的 OpenGL/Vulkan hook 与 NVIDIA Vulkan Bridge：

```ini
[API.Hook]
OpenGL=false
Vulkan=false

[NVIDIA.API]
EnableVulkanBridge=-1
```

SK 的 10bpc SDR 覆盖可以通过 `[Display.Output] Force10bpcSDR=true` 打开。

旧版 Minecraft 在启动时使用内置全屏可能销毁并重建窗口与 GL 上下文，从而触发 `No OpenGL context found in the current thread`。调试本模块时应先从窗口模式启动。

## 日志与排查

正常启动时先确认以下日志：

```text
effective min_image_count=2, max_frame_latency=1, profile=false, virtual_acquire=false
```

随后应该看到 Zink 的设备、队列和 WSI 日志。真实交换链创建时会输出 `vkCreateSwapchainKHR` 的格式、颜色空间、范围、模式以及物理尺寸；创建成功后输出 `vkCreateSwapchainKHR created swapchain=...`。如果 SK 把像素格式改成 R10 或 R16F，WGL 入口会输出 `wglChoosePixelFormat forced ...` 和 `wglSetPixelFormat forced ...`。

常见失败信息：

- `opengl32.dll not found`：模块没有在 Zink 的 `opengl32.dll` 之后加载。
- `VK_ERROR_INITIALIZATION_FAILED`：可能是 D3D12 设备、交换链或图像导入失败，也可能是 SK 修改后的 `GetDesc1` 与请求不一致。
- `swapchain was modified`：交换链请求与实际 backbuffer 不一致，通常来自探测结果和实际窗口不同，或 SK 设置发生了变化。
- `Zink wglChoosePixelFormat force ... failed`：Zink 没有接受强制构造的像素格式描述，需要检查探测到的格式与 PFD 字段。
- `vkAcquireNextImageKHR relay failed` 或 `vkQueuePresentKHR relay failed`：Vulkan relay 初始化或提交失败，通常和队列、timeline semaphore 或 fence 的导入有关。

## 已知限制

- 只覆盖当前 Zink WGL 路径实际使用的少量 Vulkan 函数。它没有完整的换链图像同步、查询、层接口和所有呈现模式。
- 一次 `vkQueuePresentKHR` 只支持一个交换链；relay 是进程级单实例，优先使用第一条有私有队列的 `VkDevice` 记录。多表面、多窗口、多设备并发场景没有完整支持。
- 探测通过一个进程级临时窗口进行一次。SK 的格式、HDR 和尺寸覆盖如果在进程运行期间改变，层不会重新探测。
- 当前 `surfaceFormats` 虽已列出 R16F，但所有格式都使用 `SRGB_NONLINEAR`，没有从 DXGI 探测和传递 scRGB/HDR10 等颜色空间。R16F 的 WGL 与 DXGI 映射存在，完整的 16 位 HDR 输出尚未验证。
- 只支持 `FIFO` 和 `IMMEDIATE`；`MAILBOX` 已因 DXGI flip model 无法可靠实现其旧帧丢弃语义而移除。`IMMEDIATE` 依赖 DXGI tearing 支持。
- `vkQueueSubmit2` 的包装没有过滤虚拟 acquire semaphore；当前默认关闭 `VIRTUAL_ACQUIRE_ENABLED`，因此不受影响。如果以后重新开启虚拟路径并把 Zink 改走提交 2，需要重新检查 acquire 等待。
- 私有 relay 队列依赖 `vkCreateDevice` 的队列 create info 改写和驱动支持；扩展后的创建失败、family 没有空位或取不到私有队列时，会退回共享 graphics queue 并保留 `queue_lock`。长时间卡顿应先通过 `profile` 查看等待阶段，并核对日志里的 `vkCreateDevice: private relay queue` 或 `relay queue fallback` 行。

## 目录结构

当前源码按职责分为三个模块：

- `src/lib.rs`：模块入口、配置、日志、假句柄分配、Vulkan 解析入口和 WGL 像素格式 hook。
- `src/vk.rs`：Vulkan 设备、队列、假 surface/swapchain 的 WSI 包装、acquire/present、relay 和提交同步。
- `src/dxgi.rs`：DXGI 适配器与交换链、D3D12 设备、backbuffer 外部内存导入、waitable、timeline fence 和 Present。

## 免责声明

本项目是实验性兼容实现，只用于学习、调试和针对特定 Minecraft、Mesa Zink 与 Special K 组合的研究。它依赖未公开的 Zink 导出细节、DXGI/D3D12 驱动行为和 Special K 的 hook 顺序，更新任一组件都可能破坏兼容性。用于游戏或在线环境之前请自行评估反作弊、稳定性和数据风险。

# RustDesk 传输性能与远程会话隐私黑屏分析

日期：2026-12-19

## 结论

- **现有 RustDesk 链路无法移除视频编码层。** riri 通过 PipeWire 向客户端暴露原始视频帧，编码和网络传输由 RustDesk 完成；不改 RustDesk，riri 只能优化送帧路径，不能替换成非视频传输。
- **性能优先的路线是 Sunshine + Moonlight。** riri 已有 `riri-sunshine`、`BeginSunshine`、虚拟输出和隐私屏蔽，天然适合硬件编码、低延迟 UDP 传输。
- **远程连接时物理屏黑屏已经实现，但 RustDesk 当前没有走私有屏幕路径。** 当前 RustDesk 选择的是 monitor 源，走 `Privacy::Shared`，只授权输入和共享当前监视器，不屏蔽物理屏。
- **若要让 RustDesk 触发黑屏，推荐让 RemoteDesktop 会话使用 `SourceKind::Virtual`**，复用现有 `Privacy::Private` 状态机、显示保护、锁屏确认和本地恢复逻辑。
- 如果需求是“远程仍看到当前物理桌面的内容，但本地物理屏黑掉”，需要新增独立的 `blackout_physical` 模式，不能和虚拟私有屏幕语义混用。

## 1. 当前采集与传输链路

### 1.1 riri 输出的是原始帧

`src/screencasting/pw_utils.rs` 中 PipeWire 格式固定为原始视频：

- `MediaType::Video`
- `MediaSubtype::Raw`
- `VideoFormat::BGRA` / `VideoFormat::BGRx`

也就是说 compositor 只负责采集和送帧，不做视频编码。

### 1.2 RustDesk 侧负责编码和传输

本机 `/usr/lib/rustdesk/lib/librustdesk.so` 包含 VP8、VP9、AV1、H264、H265 及硬件编码相关实现。视频编码是 RustDesk 协议层的组成部分，更换传输方式需要修改 RustDesk，而非仅修改 riri。

### 1.3 本机实际观测到的问题

运行中的链路为本机 `riri-portal`、`niri` 与 RustDesk 1.5.5：

```text
riri-portal: RemoteDesktop.SelectDevices ... requested=0x7 granted=0x3 (unsupported bits ignored)
niri: record_monitor connector="HDMI-A-1"
niri: got format = VideoInfoRaw { format: VideoFormat::BGRx, modifier: 0, size: 2560x1440, max_framerate 59951/1000, ... }
niri: negotiated inefficient shm stream, moving to ready state
```

可见：

- RustDesk 请求 `keyboard|pointer|touchscreen`，touchscreen 被裁剪为键盘+指针；
- 采集目标是物理显示器 `HDMI-A-1`；
- 协商结果是 2560x1440@60 的 `BGRx` SHM 全帧拷贝，而非 DMA-BUF 零拷贝。

## 2. 性能方案对比

| 路线 | 传输 / 编码 | 现状 | 适配判断 |
| --- | --- | --- | --- |
| **Sunshine + Moonlight** | 硬件 H.264/H.265/AV1，低延迟 UDP | riri 已有 `riri-sunshine`、`BeginSunshine`、虚拟输出与隐私屏蔽 | **性能优先推荐，已有部分适配** |
| **继续使用 RustDesk** | 仍为 RustDesk 视频编码 | 可调编码器、分辨率、帧率、采集方式 | 可行，但受 RustDesk 协议约束 |
| **WayVNC / VNC** | 基于 damage/tile 的压缩，非视频编码 | riri 支持 `wlr-screencopy` 和 `ext-image-copy-capture` | 可作为非视频路线，但需要更换客户端 |
| **改造 RustDesk 传输层** | 自定义协议 / 非视频传输 | RustDesk 协议基于视频帧 | 需要修改 RustDesk，不是 compositor 单侧能完成 |

## 3. RustDesk 可立即尝试的优化

### 3.1 编码器配置

当前 `~/.config/rustdesk/RustDesk2.toml` 包含：

```toml
av1-test = 'Y'
```

如果所在 CPU 没有强 AV1 编码能力，这会拖慢编码。

RustDesk 支持 `codec-preference` 配置，取值为 `auto`、`vp8`、`vp9`、`av1`、`h264`、`h265`。建议：

- 优先尝试 `h264` 或 `h265`；
- 在 Advanced Settings 中开启硬件编码；
- 使用 `vainfo` 验证 VAAPI 硬件编码可用；
- 没有硬件编码能力时不要优先 AV1。

### 3.2 降低送帧与编码成本

- 远程桌面不必固定 2560x1440@60；
- 降到 1920x1080@30 或 @60 可直接降低 PipeWire 送帧与 RustDesk 编码负载。

### 3.3 DMA-BUF 与 SHM

riri 侧在 GBM 可用且未禁用时会优先提供 DMA-BUF，但本机 RustDesk 本次协商成为 modifier 0 的 SHM 路径。

要改善需要让 RustDesk 的 `pipewiresrc` 接受 DMA-BUF modifier，或进一步排查 PipeWire 协商参数。该问题涉及 RustDesk 侧 GStreamer/PipeWire 配置，不能仅通过修改 compositor 解决。

### 3.4 网络路径

- 保持 `direct-server = 'Y'` 和正确的 `local-ip-addr`；
- 局域网直连延迟显著优于公网 relay。

### 3.5 若目标是比 RustDesk 更快

直接使用 Sunshine + Moonlight。riri 已有：

- `src/bin/riri-sunshine.rs`
- `BeginSunshine` 远程会话
- 虚拟输出与物理屏隐私屏蔽

典型链路是硬件编码 + 低延迟 UDP，比 RustDesk 通用视频编码路径更适合远程桌面。

## 4. 远程连接时物理屏黑屏

### 4.1 已有的隐私保护机制

`org.riri.Remote1` 的私有会话流程如下：

1. **Portal 选择虚拟源**
   - `SourceKind::Virtual` 标记为 private：`portal/src/session.rs:46`
   - `portal/src/screencast/mod.rs:372` 处理 `types & 4`

2. **请求进入 compositor**
   - `BeginPortal(..., private=true)`：`src/remote/service.rs:128`

3. **`display_guard::prepare` 准备显示保护**
   - 保存当前物理输出状态；
   - 创建虚拟输出；
   - 验证虚拟输出分辨率、刷新率；
   - 最后才隐藏物理输出：`src/remote/display_guard.rs:91`

4. **关闭物理输出**
   - `backend.set_monitors_active(false, false)`：`src/remote/display_guard.rs:244`
   - TTY 后端对每个 DRM surface 调用 `clear()`：`src/backend/tty.rs:2576`
   - smithay 的 `clear()` 对应 DPMS off、禁用 plane，物理屏黑屏

5. **隐私保护期间输入不会唤醒屏幕**
   - `is_shielded()` 检查 private lease：`src/remote/display_guard.rs:500`
   - 本地键鼠和远程合成输入均不能点亮物理屏

6. **会话结束恢复**
   - 请求锁屏；
   - 只有锁屏确认渲染后才恢复物理输出；
   - 锁屏未确认时物理屏保持黑屏；
   - 本地 `Recover()` 是兜底恢复方式。

此外，当 `can_create_virtual()` 为真时，portal 在 `available_source_types` 中已声明 virtual 位（4）：`portal/src/screencast/mod.rs:272`。Sunshine 会话默认 private，因此会触发黑屏保护。

### 4.2 RustDesk 当前未黑屏的原因

本机日志显示 RustDesk 选择了 monitor 源：

```text
RemoteDesktop.SelectDevices ... requested=0x7 granted=0x3
niri: record_monitor connector="HDMI-A-1"
```

在 `SelectSources` 阶段，只有客户端请求的 `types` 带 bit 4 时，portal 才会将会话设为 `SourceKind::Virtual`；否则为 `SourceKind::Monitor`，对应 `Privacy::Shared`。Shared 路径明确不屏蔽物理屏。

## 5. 两种实现方向

### 方案 A：让 RustDesk 走虚拟屏幕（推荐，改动小）

- 在 RustDesk 中选择 Virtual Display / 虚拟源，使其发出包含 bit 4 的源类型请求；
- 或者在 `riri-portal` 的 RemoteDesktop 路径中，在 `can_create_virtual()` 为真时强制使用 `SourceKind::Virtual`。

结果：

- 物理屏关闭；
- 远程看到新建的私有虚拟桌面；
- 本地会话锁屏；
- 复用已有 `display_guard` 的恢复与 `Recover()` 逻辑。

验证点：

- RustDesk 是否接受 `source_type=4` 的流；
- 远程输入能否通过 EIS 正确映射到虚拟输出；
- 退出后的锁屏确认与物理屏恢复是否正常。

### 方案 B：黑屏物理屏但仍捕获原显示器（改动较大）

适用于“远程仍看到当前物理桌面内容，只是本地屏幕黑掉”的需求。需要新增类似 `blackout_physical` 的 lease 标志：

- 不创建虚拟输出；
- 捕获原有物理 output；
- 只关闭物理 scanout/DPMS，不停止合成；
- 保持 capture/render pipeline 为该 output 产生帧；
- 把 `is_shielded()` 扩展到这种 lease；
- 恢复时重新打开 CRTC。

该方案必须在真实 TTY/DRM 环境验证 `monitors_active == false` 与渲染循环、screencast 渲染的交互，不能只改布尔值保证稳定。相比之下，方案 A 已有完整状态机和测试，风险低得多。

## 6. 建议

1. **性能优先**：优先适配并使用 Sunshine + Moonlight。
2. **继续使用 RustDesk**：
   - 移除 `av1-test` 或确认硬件能力；
   - 设置 `codec-preference` 为 `h264` 或 `h265`；
   - 开启硬件编码；
   - 降低分辨率和帧率；
   - 排查 SHM 到 DMA-BUF 的协商问题。
3. **隐私黑屏**：
   - 优先让 RemoteDesktop 会话使用 `SourceKind::Virtual`，复用现有 `Privacy::Private`；
   - 若确实需要捕获当前物理桌面同时本地黑屏，再单独实现 `blackout_physical` 模式；
   - 不要混淆“虚拟私有屏幕”和“物理屏黑屏但共享原桌面”两种语义。

## 7. RustDesk 多屏、隐私屏与虚拟屏能力补充

本节基于本机 RustDesk 1.5.5 的二进制字符串、riri portal 实现和当前运行日志。

### 7.1 是否有非视频编码传输方案

**没有用于桌面画面的非视频传输方案。**

- RustDesk 桌面画面通道传输编码后的视频帧，支持 VP8、VP9、AV1、H264、H265 及硬件编码。
- 可调画质、编码器、帧率、分辨率会改变码率和 CPU/GPU 开销，但不会把画面改成 VNC/Sunshine 那种基于 damage/tile 或远程图形命令的传输。
- 文件传输、端口转发、隧道、终端、音频是独立通道，不替代远程桌面画面通道。
- 若需要非视频桌面传输，需要更换协议/客户端，或修改 RustDesk 本身。

### 7.2 多屏幕支持

RustDesk 本身支持多屏：

- 主机侧可选择共享某个显示器或 `All monitors`；可把多个显示器作为独立窗口显示；可配置“Use all my displays for the remote session”。
- 客户端侧提供 `Switch display`、`Switch to next display`、`Switch to previous display`、`Select Monitor`、跟随当前显示器等入口。
- 协议层存在 `misc.switch_display`、`misc.capture_displays`、`misc.selected_sid`、`misc.follow_current_display`、`misc.change_display_resolution` 等字段。

但在这台机器的 **riri portal 路径上，当前只能得到单个 stream**：

- `portal/src/screencast/shared.rs` 的 `build_streams` 只构造一个 `(node_id, properties)` stream。
- RemoteDesktop 路径在 `SelectSources` 中把源设置为 `Monitor(String::new())`，`authorize` 时解析为当前聚焦的显示器；没有远程多屏列表或切换机制。
- 当前日志为 `record_monitor connector="HDMI-A-1"`，说明实际捕获的是单一物理显示器。

因此：

- **RustDesk 一般支持手动选择和切换远程屏幕**。
- **在当前 riri Wayland portal 链路上不支持多屏选择/切换**，客户端只会拿到一个 stream。
- 若要在 riri 上支持多屏，需要扩展 portal：枚举 outputs、在 Start 中返回多个独立 stream/node，并允许选择/动态切换目标 output；或者绕开 portal 使用其他采集后端。当前 `RemoteDesktop` 路径固定聚焦显示器，需要单独改用户选择流程。

### 7.3 隐私屏与虚拟屏原生支持

RustDesk 有原生功能入口和协议字段：

- 隐私模式：`privacy_mode`、`toggle_privacy_mode`、`TogglePrivacyMode`、`Enable privacy mode`；相关字符串包含 `privacy_mode_impl_virtual_display`、`privacy_mode_impl_mag_tip` 和 `no_need_privacy_mode_no_physical_displays_tip`。
- 虚拟屏：`toggle_virtual_display`、`ToggleVirtualDisplay`、`Virtual Display`、`Virtual Display Driver`；二进制中存在 `Virtual Display Driver Windows 10 2004 (build 19041)` 相关提示。

需要注意平台差异：

- Windows 上有虚拟显示器驱动和 Magnifier API 两类隐私模式实现；虚拟显示器驱动对 Windows 版本有要求。
- 在 Linux Wayland portal 路径上，虚拟/隐私源取决于客户端是否请求 portal 的 virtual source（`types` bit 4）以及 compositor 是否提供；本机当前 RustDesk 会话没有走 virtual source，而是选了 monitor。
- riri 侧已经原生实现私有虚拟屏幕和物理屏屏蔽：portal 的 `SourceKind::Virtual`（`source_type=4`）对应 `Privacy::Private`，会关闭物理输出、保持隐私屏蔽并在结束后通过锁屏确认恢复。
- 因此在本机上要复用 riri 的隐私保护，关键是让 RemoteDesktop 会话使用 `SourceKind::Virtual`：RustDesk 显式请求 virtual source，或在 riri-portal 的 RemoteDesktop 路径按策略强制使用虚拟源。注意这会让远程进入新建的私有虚拟桌面，不是“捕获当前物理桌面但本地黑屏”的语义。

### 7.8 本机 RustDesk 比 Sunshine 更清晰的原因

本机配置和日志显示，清晰度差异主要来自编码器、码率/码控模式、采集链路和客户端缩放，而不是 RustDesk 天生画质更高。

| 维度 | RustDesk 当前 | Sunshine 当前 | 对清晰度的影响 |
| --- | --- | --- | --- |
| 编码器 | RustDesk 默认可能使用 VP8/VP9 或软件编码；配置里有 `av1-test = 'Y'`，但本机 Sunshine 的 AV1 VAAPI 测试失败 | 日志显示 `hevc_vaapi`（或连接时协商到 H264），硬件编码 | HEVC/H264 硬件编码在大分辨率文字和细节上通常比 VP8/VP9 软编更锐利 |
| 码率 | RustDesk 自适应/按质量档位控制 | 日志显示 `Streaming bitrate is 7308000`（约 7.3 Mbps） | 7.3 Mbps 对 2560x1440 桌面文字偏紧，复杂画面会明显糊 |
| 分辨率/缩放 | 当前采集 2560x1440，客户端可能按窗口缩放显示 | 采集 2560x1440，但 Moonlight 端 `width=2560 height=1440`、`windowmode=2`，仍取决于窗口缩放 | 如果 RustDesk 客户端 1:1 显示，Sunshine/Moonlight 缩放窗口显示，观感差异会被放大 |
| 码控模式 | RustDesk 可调 image quality（Speed/Balanced/Quality） | Sunshine 配置 `qp = 23`；日志显示 VAAPI VBR 或 CQP，单帧 VBV | CQP/VBR 与自适应码率行为不同，静态桌面和复杂画面表现不同 |
| 采集链路 | 当前 RustDesk 是 BGRx SHM 全帧拷贝 | Sunshine 走 `wlr-screencopy`，同分辨率 60fps | 采集方式本身不直接决定“清晰度”，但影响帧率和延迟 |
| 帧率 | 取决于 RustDesk 会话 | `< /dev/null` 中 Sunshine 请求 60fps，客户端配置 `fps=120`，实际取决于协商 | 高动态画面受帧率和码率共同影响 |

更具体地说：

1. **Sunshine 当前码率明显偏低**：`7308000` bit/s ≈ 7.3 Mbps，2560x1440 桌面在文字/滚动/复杂图像下容易发糊；RustDesk 的“Best Quality / Custom Image Quality”往往使用更高码率或更偏质量的码控，因此看起来更清晰。
2. **编码器差异**：Sunshine 使用 `hevc_vaapi` 或 H264 VAAPI；RustDesk 若走 VP8/VP9 软件编码，或受 `av1-test`/`codec-preference` 影响没有选到合适的硬件编码，细节会逊于 HEVC/H264 硬编。
3. **显示缩放**：Moonlight 若以窗口模式显示（`windowmode=2`），画面会被重采样缩放；RustDesk 若以原始分辨率显示，文字锐度更高。比较画质时应在两端都使用原始分辨率 1:1 或相同缩放。
4. **码控与场景**：Sunshine 的 `qp = 23` 配合 VAAPI 的 VBR/CQP，静态桌面可用，但遇到大面积变化会掉细节；RustDesk 的 Image Quality 档位会改变 QP/码率策略，复杂画面可能更细腻。

结论：

- **Sunshine 不一定比 RustDesk 清晰；在本机它当前被 7.3 Mbps 码率和可能的窗口缩放拖低了观感。**
- 要让 Sunshine 达到或超过 RustDesk 的清晰度：
  - 提高 Sunshine 码率（`bitrate` / 客户端自定义码率），或降低 `qp` 数值；
  - 确认 Moonlight 使用 HEVC/H264 硬件解码，并关闭 4:4:4（Moonlight 当前 `yuv444=false` 是正常 SDR 配置；开启 `yuv444` 需要 HEVC 4:4:4 支持）；
  - 两端都以 2560x1440 原始分辨率、相同缩放比较；
  - 避免 Moonlight 窗口模式缩放；
  - RustDesk 端确认 `codec-preference` 和 `Hardware codec`，不要错误启用 `av1-test`。
- 若比较的是“文字清晰度”，优先用 HEVC/H264 硬件编码、提高码率、1:1 显示；若比较的是“动态流畅度”，Sunshine/Moonlight 的低延迟 UDP 和硬件编码更有优势，但需要足够码率。

[English](README.md) · 简体中文

# openlife-rs

不依赖百度闭源 SDK 的非官方 Rust CarLife 协议库，面向车机互联转接盒与手机端（Mobile Device, MD）会话开发，将标准 CarLife 协议与车机兼容策略解耦。

> 深入理解三层配置覆盖策略、字段语义与新增品牌/车型步骤，请直接阅读：[**车机 Profile 与三层配置覆盖指南**](docs/profiles.md)。

---

## 分层架构与 Workspace

OpenLife 采用严格单向依赖的四层结构：`openlife-md` 只负责标准 CarLife 协议和会话调度，不包含任何厂商或渠道号特判；所有车机兼容差异集中在 `openlife-profiles` 中声明与执行。

```mermaid
flowchart TD
    Host["宿主应用（例如 CatPlay / P2L：手机端投屏、编解码、蓝牙、UI）"]
    Profiles["openlife-profiles（渠道识别、三层静态 Profile 覆盖、ProfileBehavior 状态机）"]
    Md["openlife-md（标准 MD 会话循环、写入优先级调度、有界媒体队列、通用 SessionBehavior）"]
    Proto["openlife-proto（帧编解码、MD5/RSA 认证、协议消息与 Transport 抽象）"]
    Usb["openlife-usb（Linux FunctionFS / /dev/usb_accessory）"]
    Tcp["openlife-tcp（7 通道 TCP Listener / Connector）"]
    Trace["openlife-trace（可选传输追踪与诊断，MD/HU 共用）"]

    Host --> Profiles
    Host --> Md
    Host -.->|"按需可选"| Trace
    Profiles --> Md
    Md --> Proto
    Md -.->|"Linux 默认 feature: functionfs"| Usb
    Usb --> Proto
    Tcp --> Proto
    Trace --> Proto
```

| Crate | 职责 | 说明 |
| --- | --- | --- |
| `openlife-proto` | 协议基础层 | 外/内帧编解码、消息 ID、Protobuf 字段编解码、`auth`（MD5 v2 / RSA）、`Transport` / `Receiver` / `Sender` 抽象与共享数据结构 |
| `openlife-md` | 手机端（MD）会话引擎 | 标准 CarLife 握手、认证、音视频/导航/语音/车辆数据会话、写入优先级调度、有界 `Outlet` 队列，并重导出 `openlife-proto`；**不依赖 `openlife-profiles`** |
| `openlife-profiles` | 车机兼容策略层 | 三层静态配置继承（`generic → 品牌基线 → 具体渠道号`）与唯一兼容状态机 `ProfileBehavior`；引入时默认关闭 `openlife-md` 的 `functionfs` feature |
| `openlife-usb` | Linux USB 传输层 | 仅限 Linux，提供自管 Gadget 的 `FunctionFs` 与对接系统 `/dev/usb_accessory` 的 `Accessory` |
| `openlife-tcp` | 7 通道 TCP 传输层 | 提供 MD 监听端 `Listeners` 与 HU 连接端 `connect` |
| `openlife-trace` | 可选传输追踪层 | 独立可选 crate，MD/HU 两端共用，提供 `Transport`/`Sender` 诊断包装、计数与原始握手导出 |
| `openlife-hu` | 车机端（HU）预留 | 预留给车机端（Head Unit）协议引擎 |

---

## 快速接入与使用说明

### 1. 添加依赖

`openlife-md` 默认启用 `functionfs` feature（依赖 Linux `openlife-usb` 与 `libc`）。

- 如果在 Linux 上由 OpenLife 直接托管 USB Gadget，保持默认 feature 即可。
- 如果在外部系统提供的 `/dev/usb_accessory`、7 通道 TCP 或自定义双工流上运行（或在 macOS 上进行开发与测试），请关闭默认 feature：

```toml
[dependencies]
openlife-md = { git = "https://github.com/kuailezhiyuan/openlife-rs", default-features = false }
openlife-profiles = { git = "https://github.com/kuailezhiyuan/openlife-rs" }
# 若使用系统 /dev/usb_accessory 或 7 通道 TCP，按需添加：
# openlife-usb = { git = "https://github.com/kuailezhiyuan/openlife-rs" }
# openlife-tcp = { git = "https://github.com/kuailezhiyuan/openlife-rs" }
```

### 2. 选择传输层

同一个 MD 会话引擎运行在所有传输后端之上；单次会话只服务一台车机（HU）。

| 连接方式 | 入口 API | 硬件/系统归属与注意事项 |
| --- | --- | --- |
| Linux FunctionFS | `openlife_md::Md::new(&machine, &ports, replug_rx, signer).serve()` | 默认 `functionfs` feature 自动配置 USB Gadget 并循环服务多次重连；**唯一**会利用车速消息时间戳尝试设置系统时钟的入口 |
| Linux USB Accessory | `openlife_usb::Accessory::open()` 后传入 `openlife_md::session::run_transport(...)` | 系统已提供 `/dev/usb_accessory`，库不改动 Gadget 设置。后台读/写线程会占用未使用的 `SIGUSR1` 中断阻塞 I/O；重连前必须同时释放读写两半（`AccessoryRx` / `AccessoryTx`）。若应用自身已注册 `SIGUSR1` 处理函数，打开将直接失败 |
| 7 通道 TCP | `openlife_tcp::Listeners::bind(...)` 接 `.accept(timeout)`，再传入 `run_transport(...)` | MD 监听、HU 通过 `openlife_tcp::connect` 接入，端口依次为 `7240, 8240, 9240, 9241, 9242, 9340, 9440`（仅传内层消息）。视频通道拥塞时返回 `WouldBlock` 而不阻塞控制通道；任意一路断开或接收队列阻塞超过 `2s` 会关闭整组连接。库不负责拉起 ADB 或配置端口转发，请仅在可信网络或现有隧道中使用 |
| 自定义双工流 | `openlife_md::session::run(stream, &machine, signer, &ports)` | 调用方提供带 8 字节 USB 外帧头的 `AsyncRead + AsyncWrite` 流（例如 `tokio::io::duplex` 内存测试） |

> 断线重连时，必须为 `openlife_md::session::run_transport(connection, &machine, signer, &ports).await` 重新建立新的传输连接，并在重连前等待旧会话的 `SessionHandle::closed().await`，确保 `Outlet` 队列接收端已归还。

### 3. 配置 `Machine`、`Signer` 与 `Ports`

宿主程序通过三样参数接入会话：

- **`Machine`**（[machine.rs](crates/openlife-md/src/machine.rs)）：提供设备名称 `name`、厂商 `vendor`、蓝牙地址 `bt_address`、凭据目录 `data_dir`，以及屏幕覆盖 `screen: ScreenOverride` 和面板物理参数 `physical: Physical`（默认 12.3 英寸、100% 缩放，用于向手机端推算物理毫米尺寸）。
- **`Option<auth::Signer>`**（[auth.rs](crates/openlife-proto/src/auth.rs)）：可选的 RSA 私钥签名器（`Signer::from_pem` 支持 PEM 文本或裸 Base64 DER），仅用于旧版 RSA 挑战；CarLife 2.0 MD5 挑战无需私钥即可作答。
- **`Ports`**（[ports.rs](crates/openlife-md/src/ports.rs)）：连接会话与宿主业务组件的 7 个端口：
  - `delegate: &dyn Delegate`：生命周期、行为策略（`ProfileBehavior`）、身份、屏幕/渠道参数与同步事件回调
  - `input: Arc<dyn Input>`：接收过滤并解码后的触摸、按键与关键帧请求
  - `home: Arc<Notify>`：触发时向车机发送 `GO_TO_DESKTOP`
  - `outlet: Arc<Outlet>`：音视频、导航播报（TTS）与媒体信息队列（通过 `outlet.sink()` 写入）
  - `report: Arc<Report>`：线程安全的状态快照，供宿主状态页读取
  - `location: Arc<dyn Location>`：接收车机上报 GPS 转换后的 NMEA 语句块
  - `voice: Arc<dyn Voice>`：接收车机麦克风上行的 16 kHz 单声道 16-bit 小端 PCM

### 4. 最小宿主接入示例

下面展示如何实现 `Delegate` 并接入 `openlife_profiles::ProfileBehavior`（以内存双工流为例，实际运行请替换为 `Accessory`、`Tcp` 或 `Md::new(...).serve()`）：

```rust
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use openlife_md::channels::ChannelEntry;
use openlife_md::link::{Delegate, Event, Input, Location, Voice};
use openlife_md::machine::{Machine, ScreenOverride};
use openlife_md::{
    session, Command, HostCommand, HostNavigation, PanelInput, Ports, SessionBehavior,
    SessionHandle, SessionState, Subscriptions,
};
use openlife_profiles::ProfileBehavior;

struct AppHost {
    handle: Mutex<Option<SessionHandle>>,
}

impl Delegate for AppHost {
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        // 每次连接创建全新实例；并在连接建立之初即声明真实支持的数据订阅能力。
        // 若宿主缓存了上次车机渠道号，可通过 `.with_cached_channel(...)` 作为初始提示传入
        //（仅用于选定 Profile，不影响鉴权校验与真实上报值）。
        Box::new(
            ProfileBehavior::new(Subscriptions {
                navigation: true,
                media: false,
            })
            .with_cached_channel(None /* 替换为宿主持久化的上次渠道号 */),
        )
    }

    fn connected(&self, session: SessionHandle) {
        // 禁止在此回调内阻塞，仅保存句柄；后续在回调内使用 try_send，异步任务内使用 send().await
        *self.handle.lock().unwrap() = Some(session);
    }

    fn session(&self, up: bool) {
        // up = true 表示 MD_INFO 已发出，可开启手机侧投屏；up = false 表示会话结束
        let _ = up;
    }

    fn screen_named(&self, width: u32, height: u32, fps: u32) {
        let _ = (width, height, fps);
    }

    fn channel_id(&self, channel: Option<&str>) {
        // 记录车机真实上报的渠道号，供下次建连作为 Profile 初始提示缓存
        let _ = channel;
    }

    fn screen_chosen(&self) -> ScreenOverride {
        ScreenOverride::default()
    }

    fn channel_entry(&self, _channel: Option<&str>) -> ChannelEntry {
        ChannelEntry::default()
    }

    fn event(&self, event: Event) {
        // 会话循环内同步通知：原始输入、模块控制、订阅请求、车辆传感器数据
        let _ = event;
    }

    fn state_changed(&self, state: SessionState) {
        // 观察 video_active / microphone_active / prompt_active 的同步变化
        let _ = state;
    }

    fn voice_released(&self) {
        // 本地 VR 释放写入完成后触发（含 Ch5 半双工延迟或立即 VR_STOP 收尾；单轮助手可能触发多次）
    }
}

impl Input for AppHost {
    fn press(&self, command: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let _ = command; // 包含按键、双指降级触摸以及 Command::KeyFrame 请求
        Box::pin(async { Ok(()) })
    }

    fn panel_input(&self, input: PanelInput) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        // 覆写此方法可获取最多 10 指完整触点（Contact / TouchPhase）及 VoiceKey(bool)
        let _ = input;
        Box::pin(async { Ok(()) })
    }
}

impl Location for AppHost {
    fn fix(&self, nmea: &str) {
        let _ = nmea;
    }
}

impl Voice for AppHost {
    fn mic(&self, pcm: &[u8]) {
        let _ = pcm;
    }
}

async fn run_example() -> anyhow::Result<()> {
    let host = Arc::new(AppHost {
        handle: Mutex::new(None),
    });
    let outlet = Arc::new(openlife_md::outlet::Outlet::new());
    let sink = outlet.sink();

    let ports = Ports {
        delegate: &*host,
        input: host.clone(),
        home: Arc::new(tokio::sync::Notify::new()),
        outlet,
        report: Arc::new(openlife_md::report::Report::new()),
        location: host.clone(),
        voice: host.clone(),
    };

    let machine = Machine::default();
    let (stream, _peer) = tokio::io::duplex(64 * 1024);

    // 运行会话（实际使用时替换为 Accessory / Tcp Connection）
    session::run(stream, &machine, None, &ports).await?;

    // 通过 sink 向车机投递视频/音频/元数据，通过 SessionHandle 发送导航与助手控制
    let _ = sink;
    let _ = HostCommand::Navigation(HostNavigation::SourceChanged);
    Ok(())
}
```

### 5. 集成时的关键规则与边界

1. **订阅能力必须在连接开始时声明**：`HU_DATA_SUBSCRIBE` 能力查询可能早于 `HU_STATISTIC_INFO` 到达（实车抓包中曾早约 0.65 ms），因此需要在 `ProfileBehavior::new(Subscriptions { navigation, media })` 时就确定声明的能力。
   - `navigation = true`：响应模块 `0` 查询；仅在车机订阅处于激活状态时下发 `NEXT_TURN`。
   - `media = false`（默认）：保留原有非订阅模式，可直接主动推送 `MEDIA_INFO` 与进度条且不受 `HU_DATA_SUBSCRIBE_STOP(2)` 关闭。
   - `media = true`：响应模块 `2` 查询，并在首次 `START` 前保持静默、仅在激活期间下发歌曲与进度。
   - 通用和本田在路线结束或换源时，若箭头已显示且仍订阅，先发 `action=3, next_turn=24` 撤下箭头，随即发 `NAVI=0`。Ch4 继续播完。
2. **控制队列与媒体队列**
   - `SessionHandle` 的 FIFO 容量为 8。`HostCommand::Navigation`、`Assistant`、`Microphone`、`Call` 与 `PhoneActive(bool)` 共用该队列，通过 `send` / `try_send` 发送，在 `MD_INFO` 和初始模块列表发出后按序执行。发送成功仅表示入队。
   - **`Outlet::sink()`**：用于推入高频媒体与状态流——`video`/`submit_video`（默认 8 帧，优先保留关键帧）、`media`（28 帧 + 2 个控制预留槽，防止 `Format`/`Ended` 被满队列 PCM 挤掉）、`navi`（8 帧 + 2 个控制预留槽，支持通过 `Navi::Format` 切换采样率，最后一帧 PCM 本地写入确认或收到 `Navi::Ended` 后保留播放器 `1500 ms`，同格式续播复用播放器，切换格式、助手启动和非静音通话可立即打断）、`playing`（8 帧，封面限制 `MAX_ARTWORK` = 30 KiB）以及 `stream(bool)`（切换视频源时清理待发帧并推进代次）。
3. **音频控制的职责分工**
   - 宿主（如 CatPlay）选择当前手机和输入流，处理导航与提示音的优先级，提交有效 PCM 和助手、通话意图。命令队列满时，按顺序重试未入队的命令。
   - `openlife-md` 负责 CarLife 通道交接、写入顺序和尾音。助手接管导航时，直接提交 `AssistantCommand::Start`，无需先发 `Navi::Ended` 或等待 `prompt_active` 清零。`Navi::Ended` 表示播报输入结束，播放器仍可播完尾音。导航与助手不会主动停止 Ch3 音乐，非静音通话仍会抢占。写入确认只代表本地写完，车机能否出声仍需实测。
   - 助手与非静音通话在开始时从 `SessionBehavior::audio_profile()` 读取并冻结本轮/本通配置（通用和本田基线默认 Ch4 `TtsHalfDuplex`，本田 `20772104` 默认 Ch5 `VrHalfDuplex`，通话均默认 `CallMode::DownlinkOnly`）；`ProfileBehavior` 可通过 `.with_audio_config(|audio| ...)` 闭包手动切换助手模式（如 `VrHalfDuplex` / `VrFullDuplex`）或通话模式，仅作用于后续新轮次或新通话，不影响进行中的会话。
   - 用 `HostCommand::Assistant` 发送 `Start { microphone }` 开启一轮（`microphone: false` 时不提前占用 VR），随后用 `Microphone(bool)` 控制收音。用 `Reply`（16 kHz 单声道 PCM16LE）或 `TtsHalfDuplex` 下的 `ReplyAt { rate }` 指定回复格式，再发送 `Data { timestamp_ms, data }`。两种半双工模式下，实际请求收音按 `MIC_START → VR=1`，关麦按 `MIC_END → VR=0` 并释放；回复前关麦，恢复收音前停止回复。`VrFullDuplex` 允许独立控制录放，车机仍可能在录音时静音。
   - `TtsHalfDuplex` 下，Ch4 在收到首包 PCM 时先确保 `NAVI=1` 再开启播放（与活动导航路线共享 `NAVI`，不误关路线状态）。段内最后一帧本地写入确认后静默 700 ms，播放器自动关闭；后续数据可按原采样率重开，也可先用 `ReplyAt` 换采样率或用 `Reply` 恢复 16 kHz。
   - `VrHalfDuplex` 下，收到 `Reply` 即关闭并释放已开启的麦克风，首包有效 PCM 到达才按 `VR=1 → VR_INIT → VR_DATA` 开启 Ch5（直接回复无多余 `MIC_END`），首包写完后才报告 `reply_active=true`；空回复不发 `VR_INIT` 或 `VR_STOP`。正常 `ReplyEnded` / `Finish` 若已播过 PCM，则先发 `VR=0`，2 秒后再发 `VR_STOP` + `VR_AUDIO_INTERRUPT` 并触发 `voice_released`；连续回复首包 PCM 按 `VR=1 → VR_STOP → VR_INIT → VR_DATA` 发送；硬 `End`、切回收音或抢占立即发 `VR_STOP`。Ch4 `TtsHalfDuplex` 与 `VrFullDuplex` 不变（该 Ch5 策略受小米对照启发，尚未实车验证）。
   - 中间段结束发 `ReplyEnded`，末段自然结束发 `Finish`。OpenLife 会将已打开的 Ch4 播放器保留 1500 ms，没有播放器则立即收尾。要立即取消可发 `End`。收尾写入完成后通过 `assistant_changed(None)` 通知宿主。
   - `Finish` 入队后即可投递新的播报。若用 `End` 立即取消，等 `assistant_changed(None)` 后再投递。切换导航和提示音时，先发送新音源的 `Navi::Format`，再发送首包 PCM。若要再次收音或回复，发 `Start { microphone }`，再按需发 `Reply` 或 `ReplyAt` 和 `Data`。同采样率的 Ch4 回复可以复用播放器。导航、录音和非静音通话都能打断等待。
   - 独立录音用 `HostCommand::Microphone(bool)`，可与普通导航播报共用，状态通过 `Delegate::state_changed` 和 `Delegate::voice_released` 通知。
   - 通话通过 `HostCommand::Call(CallCommand::Start { microphone, muted })` 启动：`muted = true` 进入 `CallMode::Muted` 且不打断当前音频归属（如蓝牙通话）；`muted = false` 冻结 `audio_profile().call`（默认 `DownlinkOnly`），随后用 `CallCommand::Microphone`、`Pcm`（按 `CallMode::playback_format()`）、`End` 驱动。
   - 即使通话全程走蓝牙 HFP，也可用 `session.try_send(HostCommand::PhoneActive(true))` 上报系统通话活跃，挂断、换手机或手机断开时发送 `HostCommand::PhoneActive(false)`（队列满时重试，完成后再换源）。系统通话活跃期间会阻止原生会话接管；通过 `CallCommand` 托管的通话音频独立控制。
   - 回调顺序：`Delegate::assistant_changed` 报告显式轮次冻结的模式与本地确认的收放状态；`Delegate::voice_released` 在单轮助手中可能因收音与播报分段释放而触发多次，轮次结束以 `assistant_changed(None)` 为准；`Delegate::call_changed(Some(mode))` 在受理 `Start` 时先于播放写入触发。非静音通话接管助手轮次时，`call_changed(Some(mode))` 先于 `assistant_changed(None)`（后者在助手收尾写入完成后、通话播放 `INIT` 前触发）。通话接管后需等 `call_changed(None)` 再恢复普通音频流，断线时在 `session(false)` 清空状态。
4. **会话写入优先级调度**：事件循环优先服务控制通道与本地写入完成确认，其次按序推进音频队列与 Ch4 导航播报，最后在 Ch3 音乐与 Ch2 视频之间交替调度，防止大流量视频饿死控制信令或语音播报。
5. **输入与事件观测**：无论 `SessionBehavior::accept_input` 是否过滤掉某个输入（例如本田的同点重复按下过滤，或通用 `StandardBehavior` 的 Ch1 `VR=1` 唤醒 1500 ms 回声过滤与跨通道 500 ms 语音键去抖），`Delegate::event(Event::Input(...))` 始终能观察到原始报文。

---

## 握手、认证与车况协议概览

- **手机端问候**：收到首个有效 `HU_PROTOCOL_VERSION` 后按顺序发送 `MATCH_STATUS`、`FOREGROUND`、`SCREEN_ON`、`MD_INFO`，随后触发 `Delegate::session(true)`；`500 ms` 后上报初始 `MODULE_STATUS`（v1 报 5 个模块，v2 及以上报 7 个模块）并派发 `SessionEvent::Ready`。重复版本号和 `HU_INFO` 不会重启问候。
- **统计与认证**：每次 `HU_STATISTIC_INFO` 触发 `MD_AUTHEN_RESULT`、`FEATURE_CONFIG_REQUEST`、`CAR_DATA_SUBSCRIBE`。身份可通过 `Delegate::mobile_identity` 覆盖（同时作用于 `MD_INFO` 与认证）。
  - 挑战为 `2.0;<nonce>`（且 nonce 非空）时：返回 UTF-8 字符串 `"CARLIFE" + brand + model + sdk + nonce` 的小写十六进制 MD5，其中 `sdk` 对应 `MD_INFO` 字段 20，无需私钥。
  - 其他非空挑战：使用调用方传入的 RSA `Signer`；未提供时保持未应答并继续会话。
- **车辆数据**：MD 收到 `HU_CAR_DATA_SUBSCRIBE_DONE` 后，仅针对车机返回清单中的 GPS（`flag=1` WGS84 或 `flag=2` GCJ-02）与车速分别发起 `CAR_DATA_SUBSCRIBE_START`。`VehicleData` 支持解析 Ch1 或 Ch7 上报的 `Speed`、`Gps`、`Gyroscope`、`Acceleration` 与 `Oil`。

---

## 车机兼容与三层配置策略

OpenLife 将所有非标准车机兼容逻辑收口在 [`openlife-profiles`](crates/openlife-profiles) 中，核心策略为：

1. **三层静态配置继承**：`Profile::generic()`（标准 CarLife 默认基线） → `<brand>::base()`（品牌共性基线，如 `honda::base()`） → `<brand>::hu_<channel>()`（具体渠道号覆盖，如 `honda::hu_20772104()`）。
2. **运行时单一状态机（`Ready` 定型）**：每条连接由 `Delegate::behavior()` 创建唯一的 `ProfileBehavior`，内部组合已解析的 `Profile` 与标准 `StandardBehavior`；在 `500ms` 握手窗口内收到 `HU_STATISTIC_INFO` 可直接切到目标 Profile，进入 `Ready` 后锁定不可变。若 `Ready` 后才收到解析结果不同的渠道号，会话返回 `"profile mismatch after Ready; reconnect required"`，宿主保存真实渠道号后重连一次即可命中缓存（可用 `ProfileBehavior::with_cached_channel` 传入）。
3. **跨层屏幕参数优先级**：
   - 分辨率：`Profile.video.fixed_size` > `Machine.screen.size` > `ChannelEntry.preset` > 车机请求（缺省 `1280×720`）
   - 帧率：`Machine.screen.fps` > `ChannelEntry.preset.fps` > 车机请求（`3..=60`，缺省 `30`）

目前已内置并实车验证 **本田 `20772104`**（十一代思域 Honda CONNECT 3.0）。关于完整的三层覆盖规则、每项配置字段语义、现存边界以及如何新增品牌或车型，请参阅：

👉 [**docs/profiles.md — 车机 Profile 与三层配置覆盖指南**](docs/profiles.md)

---

## 传输追踪与诊断（`openlife-trace`）

`openlife-trace` 是独立可选 crate，供 MD 与 HU 两端共用。其他 crate 默认不依赖它，不引入会话层或 UI 依赖，可直接包装任意 `Transport`（或 `Sender`）。

- 用 `Diagnostics::new(Role::Md)` 或 `Diagnostics::new(Role::Hu)` 指定本端。调用 `diagnostics.wrap(transport, mode, observer)` 包装连接，单独包装发送端可用 `wrap_sender`。按传输方式选择 `Mode::Usb` 或 `Mode::Tcp`。
- `Observer` 回调同步执行，应避免阻塞。`raw_frame` 在提交前（`submitted`）和接收后（`received`）借用完整内帧，包含音视频。
- 开启 `debug_enabled()` 后，`log` 输出中文摘要，`control` 提供原始控制报文负载。中文日志默认过滤心跳、播放进度和音视频数据包，可用 `include_frequent()` 显示。
- `status(mode)` 返回收发计数和耗时。`handshake()` 手动导出有容量限制的 Ch1 握手记录，包含未脱敏的设备信息。重连前用 `reset_handshake()` 清空。
- TCP 普通发送返回 `socket_queued`，表示已入队。USB 和确认写入完成后记录 `written`，表示本地已写完，实际播放情况仍需对端验证。

---

## 构建与验证

工作区测试全部基于内存流、Socket Pair 与 TCP 回环实现，不需要真实车机、USB 硬件或签名私钥：

```sh
cargo check --workspace --locked
cargo test --workspace --locked
cargo test -p openlife-md --no-default-features --locked
```

在 macOS 上开发时，`openlife-usb` 的 Linux 实现和 `openlife-md` 默认 `functionfs` feature 会被条件编译跳过；完整 Linux 行为与交叉构建请以 Linux 环境和 CI 为准。

[`crates/openlife-proto/proto`](crates/openlife-proto/proto) 中按领域分组的 proto2 定义参考自 [674809/carlife](https://github.com/674809/carlife/tree/f9522db31a5244b89a2f3f555b2e0ad882b48674/CarLife-Vehicle-Lib/LibSource/protobuf/proto)（Apache 2.0）并对照 [MeshHun/carlife_pc_tool](https://github.com/MeshHun/carlife_pc_tool/tree/966b0e67bffc4bf105f3d2df2ec68155a87c725c) 整理。构建时由 `prost-build` 配合 `protoc-bin-vendored` 自动生成 `openlife_proto::wire`，在支持的构建机上无需手动安装 `protoc`；外层帧编解码与业务校验仍单独处理。

---

## 来源与许可

本项目衍生自 [`0x5e/cp2cl` (`crates/carlife-md`)](https://github.com/0x5e/cp2cl/tree/f73ed1614e980ba93d44fc96ad24471cd12e0734/crates/carlife-md)（commit `f73ed1614e980ba93d44fc96ad24471cd12e0734`）。

协议参考包括：
- [674809/carlife](https://github.com/674809/carlife/tree/f9522db31a5244b89a2f3f555b2e0ad882b48674)（C++ Schema 与 Android 示例）
- [MeshHun/carlife_pc_tool](https://github.com/MeshHun/carlife_pc_tool/tree/966b0e67bffc4bf105f3d2df2ec68155a87c725c)（消息 ID 与编解码）
- [SadykovIV/Carlife_on_box](https://github.com/SadykovIV/Carlife_on_box/tree/d9397d90a1f32670f034eb07cdbe28d887a179d8)（触摸、订阅与视频/语音参考）
- [YegorkaPomidorka/headswap](https://github.com/YegorkaPomidorka/headswap/tree/c531d54507fc512badfcce82034ef62d53f6cf6b)（CarLife 2.0 握手/MD5 挑战格式与多车型实车兼容经验）

依据 `GPL-3.0-or-later` 许可证发布，详情见 [LICENSE](LICENSE)。

# 车机 Profile 与三层配置覆盖指南

本文档说明 `openlife-profiles` 的设计初衷、三层静态配置覆盖策略、当前字段语义，以及后续新增汽车品牌、具体车型（渠道号）或新兼容能力的标准开发流程。

配套文档：[中文使用说明](../README.zh-CN.md) · [English README](../README.md)

---

## 1. 为什么采用「静态三层配置 + 单一状态机」架构

在早期的历史实验分支（`backup/main-before-reset`）中，兼容逻辑曾采用多模块分散协作：宿主侧拆出独立 Tokio 任务（`NavigationDriver`）、独立的视频恢复策略（`VideoRecoveryPolicy`）、动态补丁（`PolicyPatch`）以及多套跨任务回执通道。到后期，仅仅为了实现“HUD 导航与 Ch4 语音播报共用 `NAVI` 模块状态”，就需要联动修改 11 个文件、800 余行代码，状态同步与竞争条件迅速失控。

基于这次重构经验，OpenLife 定下四条架构边界（详见源码 [openlife-profiles](../crates/openlife-profiles/src/lib.rs) 与 [openlife-md](../crates/openlife-md/src/session/behavior.rs)）：

1. **三层继承只发生在静态配置上，运行时每条连接始终只有一个决策者**：
   > 一个连接 → 一个 MD 事件循环（`openlife-md`）→ 一个 `SessionBehavior`（`ProfileBehavior` 组合 `StandardBehavior`）→ 一个有序写入执行器（`Writes`）。
2. **静态配置（数据）与运行时状态机严格分离**：
   - `Profile`、`VideoProfile`、`AudioProfile`、`Hud` 是纯 `Copy`、`const fn` 可构造的静态数据结构，只描述“这台车需要什么策略”，不包含定时器、锁、通道或运行态。
   - 所有连接期状态（按压防抖记录、HUD 缓存与更新节流、通话导航锁存、蓝牙音源锁存，以及组合在 `StandardBehavior` 内的语音键/VR 回声防抖）全部集中由每连接独占的 `ProfileBehavior` 管理。
3. **纯函数组合覆盖，拒绝 Trait 继承树、宏与一车一状态机**：
   - Rust 的 supertrait 只能约束接口，不能自动合并字段默认值；若用 trait 继承表达 `默认 → 品牌 → 车型`，极易演变成每台车写一套 `SessionBehavior` 实现，导致行为碎片化。
   - 使用普通 `struct` + `const fn` 逐层覆写字段，使“某个渠道号相对基线改了哪些参数”在代码中一目了然，也便于直接编写单元测试断言每层的增量差异。
4. **严格单向依赖边界**：
   - `openlife-md` **不依赖** `openlife-profiles`，源码中不允许出现任何汽车品牌名或渠道号特判。
   - `openlife-md` 只提供厂商无关的 `SessionBehavior` 扩展点；`openlife-profiles` 单向依赖 `openlife-md` 并在其上执行兼容策略。

---

## 2. 三层配置覆盖策略与解析优先级

### 2.1 三层配置继承结构

```mermaid
flowchart TD
    L1["第 1 层：Profile::generic()（标准 CarLife MD 默认基线，所有特例关闭）"]
    L2["第 2 层：brand::base()（品牌基线，例如 honda::base()，只放多车型实车确认的共性）"]
    L3["第 3 层：brand::hu_channel()（具体车型/渠道号，例如 honda::hu_20772104()）"]
    RT["openlife_profiles::resolve(channel) → ProfileBehavior（单连接唯一执行状态机）"]

    L1 -->|"let mut profile = Profile::generic()"| L2
    L2 -->|"let mut profile = base()"| L3
    L3 -->|"SessionEvent::ChannelId(channel)"| RT
```

| 层级 | 定义位置 | 职责与覆盖规则 | 当前状态 |
| --- | --- | --- | --- |
| **L1 默认基线** | [`Profile::generic()`](../crates/openlife-profiles/src/lib.rs#L37) | 对应标准 `StandardBehavior`：所有 `Option` 为 `None`、布尔开关为 `false`，零额外定时器、零额外报文 | 稳定基线，不因单款车机问题修改默认值 |
| **L2 品牌基线** | [`honda::base()`](../crates/openlife-profiles/src/honda.rs#L10) | 基于 `Profile::generic()`，只覆写**同品牌多款车机共同验证**的共性参数 | 当前刻意保持等于 `Profile::generic()`，避免把单车特例提前泛化到整个本田品牌 |
| **L3 具体渠道号** | [`honda::hu_20772104()`](../crates/openlife-profiles/src/honda.rs#L14) | 基于 `<brand>::base()`，仅修改该渠道号实车确认需要的字段；若某字段需撤回品牌基线设置，也可在此显式覆盖回 `None` / `false` | 已内置东风本田十一代思域 `20772104`（Honda CONNECT 3.0） |

### 2.2 渠道匹配优先级（`resolve`）

CarLife 车机在握手阶段会发送 `HU_INFO` 与 `HU_STATISTIC_INFO`。由于实车抓包证实部分车机（例如本田 `20772104`）的 `HU_INFO` 中 `manufacturer` 与 `model` 均为空字符串，`openlife-profiles` 统一使用 `HU_STATISTIC_INFO` 的字段 4 `channel` 进行识别：

[`openlife_profiles::resolve(channel: Option<&str>) -> Profile`](../crates/openlife-profiles/src/lib.rs#L59) 遵循以下匹配优先级：

1. **精确渠道号匹配（最高优先）**：例如 `Some("20772104") => honda::hu_20772104()`。
2. **品牌前缀 / 规则匹配（按需引入）**：当确认某品牌前缀规则安全时，放在精确匹配之后；这是因为同品牌中可能存在例外渠道号（如参考上游 HeadSwap 记录的本田 CR-V 6 `21580005` 就不在 `2077`/`2083` 前缀内），且同一前缀下不同车型（如 `20772104` 与 `20772122`）可能需要各自的参数覆盖。
3. **默认兜底**：`None` 或未命中任何规则的渠道统一返回 `Profile::generic()`，确保未知车机永远按标准 CarLife 协议运行。

### 2.3 跨层多来源参数覆盖优先级

除了 `Profile` 内部的三层继承，运行期在 `openlife-md` 还会遇到宿主配置、渠道预设表与车机请求并存的情况，其优先级规则在 [session.rs](../crates/openlife-md/src/session.rs) 中固定如下：

1. **视频画布分辨率**（首次 `HU_VIDEO_ENCODER_INIT` 锁定，见 [`screen_in_place_of`](../crates/openlife-md/src/session.rs#L1568)）：

   `Profile.video.fixed_size`（`profile`） **>** `Machine.screen.size`（`config`） **>** `ChannelEntry.preset`（`channel_map`） **>** 车机请求 / 缺省回落 `1280×720`（`car`）

2. **视频帧率**（与 `fixed_video_size` 解耦，独立协商）：

   `Machine.screen.fps`（`config`） **>** `ChannelEntry.preset.fps`（`channel_map`） **>** 车机请求，限制 `3..=60`，缺省回落 `30`（`car`）
   - 收到动态变帧率 `HU_VIDEO_ENCODER_FRAME_RATE_CHANGE` 时，仅当 `Machine.screen.fps` 与 `ChannelEntry.preset` 都未设置且请求值在 `3..=60` 时才采纳新帧率；否则保留当前帧率并回复 `VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE`。
3. **模块控制（`HU_MODULE_CONTROL`）**（见 [`handle`](../crates/openlife-md/src/session.rs#L1367)）：
   - 标准媒体控制（`MUSIC_MODULE` 状态 `0`/`1` 对应 `Command::Pause`/`Command::Play`）优先于 `SessionBehavior::module_command()`。
   - 若 `!behavior.carlife_music()`（例如本田 `20772104` 处于蓝牙音源保护），会话直接拦截该 `MUSIC` 控制并回复 `MODULE_STATUS MUSIC=0`，不再触发手机播放/暂停。
   - 其余模块控制尝试 `behavior.module_command()`，并经 `behavior.accept_module_command()` 过滤后再投递给宿主。

### 2.4 运行时切换与时序边界

在 CarLife 会话中，`HU_STATISTIC_INFO`（携带 `channel`）的到达时机由车机决定，因此必须区分**识别前决定**与**识别后切换**：

| 阶段 / 状态 | 能否依赖 `ChannelId` | `openlife-md` 与 `ProfileBehavior` 的实际处理 |
| --- | --- | --- |
| 手机端问候与身份 | 不可（发生在 `HU_STATISTIC_INFO` 之前） | 统一使用 `SessionBehavior::handshake` 与 `Delegate::mobile_identity` |
| 订阅能力声明 | 不可（实车曾早于 `channel` 0.652 ms 到达） | 必须在连接创建 `ProfileBehavior::new(subscriptions)` 时传入 |
| `AUDIO_TRANSMISSION_MODE=1` | 无论早到/晚到均可生效 | 在 `feature_configs()` 中用 `self.bluetooth_music \|= ...` 锁存整场会话 |
| 视频画布尺寸 | 首次 `HU_VIDEO_ENCODER_INIT` 前有效 | 首次 `INIT` 后 `init_format` 锁定；之后再收到新 `ChannelId` 或重复 `INIT` 不改画布 |
| 视频队列预算与关键帧恢复 | 支持动态更新 | 收到 `ChannelId` 触发 `standard.set_video_recovery(...)` 与 `Session::configure_video_queue()`；尚未完成的 `EncoderReset` 需求会保留 |
| 活动路线、Ch4 播报与 TBT 订阅 | 支持平滑衔接 | 迟报 `ChannelId` 时保留 `hud.route`、`hud.tts_holds_navi` 与 `tbt_active`；若切换回不支持 `hud` 的 Profile 且仅 TTS 持有导航，自动补发 `NAVI=0` |
| 助手轮次与通话音频（`AudioProfile`） | 每轮 / 每通开始时冻结 | `openlife-md` 在 `AssistantCommand::Start` 或非静音 `CallCommand::Start` 时读取一次 `SessionBehavior::audio_profile()`（含 `ProfileBehavior::with_audio_config` 闭包覆盖）并冻结到本轮/本通结束；新的 `ChannelId` 或配置变化仅从下一轮/下一通生效 |
| 重复 `ChannelId` 变更 | 仅配置变化时重置局部状态 | 仅当 `resolve(channel) != self.profile` 时清空 `held` 与 `hud` 转向缓存；`StandardBehavior` 内的语音键去抖与 VR 回声时间窗跨车型识别保持 |

---

## 3. `Profile` 全字段参考与本田 `20772104` 配置拆解

### 3.1 `Profile`、`VideoProfile`、`AudioProfile` 与 `Hud` 字段总表

代码定义见 [crates/openlife-profiles/src/lib.rs](../crates/openlife-profiles/src/lib.rs#L10-L64) 与 [crates/openlife-profiles/src/honda.rs](../crates/openlife-profiles/src/honda.rs#L14-L57)。

| 字段 | 类型 | `Profile::generic()` | `honda::hu_20772104()` | 对应的 `SessionBehavior` 接口 | 运行时效果与本田 `20772104` 依据 |
| --- | --- | --- | --- | --- | --- |
| `channel` | `Option<&'static str>` | `None` | `Some("20772104")` | — | 标识命中的精确渠道号 |
| `video.fixed_size` | `Option<Size>` | `None` | `Some(1280×720)` | `fixed_video_size()` | 覆盖车机请求的 `1024×768`，固定为 720p；帧率仍按表独立协商 |
| `video.pause_keepalive` | `Option<Duration>` | `None` | `Some(2s)` | `video_pause_keepalive()` | CarLife v2+ 视频 `PAUSE` 期间每 2 秒发送空 `VIDEO_DATA` 保活 |
| `video.recover_on_foreground` | `bool` | `false` | `true` | `recover_video_on_foreground()` | `PAUSE` 后收到 `HU_GO_TO_FOREGROUND` / `HU_VEHICLE_FOREGROUND` 恢复出图并等新 IDR；播放中收到则按节流请求 IDR；不绕过首次 `START` |
| `video.max_frame_bytes` | `Option<usize>` | `None`（走协议上限 600 KiB） | `Some(580_000)` | `max_video_frame_bytes()` | 单个完整视频 AU（含 SPS/PPS，不含协议头）超过 580,000 B 时丢弃并锁定等待新 IDR |
| `video.queue` | `Option<VideoQueueLimits>` | `None`（仅 8 帧容量，优先保关键帧） | `Some(256 KiB, 250 ms)` | `video_queue_limits()` | 控制 8 帧队列总字节数与单帧最大等待时长；溢出或过期整链清理并阻断依赖帧直至新 IDR |
| `video.recovery` | `Option<VideoRecovery>` | `None` | `Some(refresh 2s, retry 1.5s)` | `StandardBehavior::set_video_recovery()` | 本地写入合格 IDR 后 2 秒在队列空闲时请求刷新（繁忙每 100 ms 复查）；丢失等待期间每 1.5 秒重试 |
| `media_max_age` | `Option<Duration>` | `None` | `Some(300ms)` | `media_max_age()` | 过期丢弃超过 300 ms 的排队音乐 PCM（`Format` 与 `Ended` 永不过期），并开启 PCM 本地写确认 |
| `duplicate_down_window` | `Option<Duration>` | `None` | `Some(150ms)` | `accept_input()` | 未抬起时过滤 150 ms 内同坐标单指重复 `DOWN`（过滤后 `Delegate::event` 仍可观察原始事件） |
| `hud` | `Option<Hud>` | `None` | `Some(1s)` | `tts_requires_navi()`, `on_event()`, `next_deadline()` | 开启 NAVI 后等待车机重新订阅。同向同路名且距离未反增 ≥40 m 时按 `update_interval` (1s) 合并；静默或重复上报相同内容时不发 `UPDATE`；`TurnPending` 保留屏幕显示但暂停刷新；路线结束或换源时立即释放 NAVI，Ch4 继续播完；路名按 24 显示格 / 14 码点 / 31 字节裁剪补空格，空路名补中文 |
| `audio.assistant` | `AssistantMode` | `TtsHalfDuplex` | `VrHalfDuplex` | `audio_profile()` | 通用和本田基线默认 Ch4 TTS 半双工，仅 `20772104` 默认 Ch5 VR 半双工。宿主可用 `ProfileBehavior::with_audio_config` 显式覆盖。每轮在 `AssistantCommand::Start` 时固定模式，Ch5 回复使用 `Reply` 和 16 kHz 单声道 PCM16LE，`ReplyAt` 仅用于 Ch4。Ch5 `VrHalfDuplex` 的正常 `ReplyEnded`/`Finish` 播过 PCM 后先发 `VR=0`、2 秒后发 `VR_STOP` + `VR_AUDIO_INTERRUPT` 再触发 `voice_released`，连续回复首包 PCM 发 `VR=1 → VR_STOP → VR_INIT → VR_DATA`，硬 `End`/回听/抢占立即 `VR_STOP` 均属 `openlife-md` 通用逻辑（Ch4 与全双工不变；受小米对照启发，尚未实车验证）。 |
| `audio.call` | `CallMode` | `DownlinkOnly` | 继承默认 | `audio_profile()` | 非静音 `CallCommand::Start { microphone, muted: false }` 冻结该模式；宿主同样可通过 `ProfileBehavior::with_audio_config` 覆盖，`muted: true` 固定走 `CallMode::Muted`。`HostCommand::PhoneState` 独立于通话 PCM，由 MD 统一处理。挂断恢复和换手机清理见[电话状态说明](../README.zh-CN.md)。 |
| `bluetooth_music`（运行态） | `bool` | 初始 `false` | 可由 `.with_bluetooth_music()` 或 `AUDIO_TRANSMISSION_MODE=1` 置 `true` | `feature_configs()`, `carlife_music()` | 与 `20772104` 组合时关闭 CarLife 音乐通道：初始/控制 `MUSIC` 均回 `0` 且不发 `Play`/`Pause`，Ch3 静音；Ch6 播放硬键与歌曲元数据订阅不受影响 |

> 注：Ch1 `VR=1` 映射 `Command::Siri` 唤醒、1500 ms VR 回声过滤与跨通道 500 ms 语音键去抖已下沉到 `openlife-md` 的通用 `StandardBehavior`（跨车型识别保持），不再作为 `Profile` 特例字段；`AudioProfile` 也仅保留 `assistant` 与 `call` 两个模式字段。

### 3.2 当前实现中仍绑定本田的细节（扩展前必读）

为了保持首版简洁，[`crates/openlife-profiles/src/behavior.rs`](../crates/openlife-profiles/src/behavior.rs) 中还有以下几处尚未提升为 `Profile` 配置字段的本田实现：

1. **路名格式化与结束包**：当 `Profile.hud.is_some()` 时，`HudState::send_turn` 直接调用 [`honda::cluster_road`](../crates/openlife-profiles/src/honda.rs#L62)。通用和本田在路线结束或换源时，若箭头已显示且仍订阅，先发 `action=3, next_turn=24`，再立即发 `NAVI=0`。结束包路名通用为空，本田用“目的地”。Ch4 播完不重复发 `NAVI=0`。
2. **蓝牙音乐保护门控**：[`ProfileBehavior::carlife_music`](../crates/openlife-profiles/src/behavior.rs#L208-L210) 目前直接判断 `self.profile.channel == Some(honda::CHANNEL_20772104) && self.bluetooth_music`。
3. **仪表重新订阅**沿用 HeadSwap `8297ac0` 的时序。每次开启 NAVI 后缓存最新转向，车机发来 `SUBSCRIBE_START(0)` 时直接回复一次有效的 `SHOW`，不再切换 NAVI。若旧订阅仍有效，满 1500 ms 后可在下次收到转向数据时继续处理。没有有效订阅时不发卡。首显前可复用开启不足 5 秒且尚未显示过箭头的 NAVI。若本次开启已过期、上一条路线已用过这次开启，或距上次发卡已满 10 秒后收到新数据，则发 `NAVI=0 → 1` 并重新等待。这些时间判断不增加定时器。
4. **HUD 距离跳变阈值**：`HudState::update_turn` 中的 `40 m` 距离反增豁免阈值目前为常量。

> **架构约定**：如果后续新增第二个品牌或新车型恰好需要其中某项能力但具体阈值/格式不同，**不要**在 `behavior.rs` 里继续追加 `if channel == ...` 分支，而应先把对应配置抽成 `Profile` / `Hud` 上的明确字段（例如 `protect_bluetooth_music: bool` 或 `RoadFormat` 枚举），保持状态机逻辑唯一。

---

## 4. 后续新增品牌、车型或兼容能力的标准步骤

### 场景 A：在已有品牌下新增一个具体车型（渠道号）

以在 `honda` 下新增渠道号 `20772122` 为例：

1. **采集并核对实车证据**：确认 `HU_STATISTIC_INFO` 的 `channel` 与 `versionName`、`HU_INFO`、`HU_FEATURE_CONFIG_RESPONSE` 及复现日志；只移植实车已确认需要的差异，不要把其他车型的经验参数盲目复制过来。
2. **在品牌模块中定义常量与构造函数**（[`crates/openlife-profiles/src/honda.rs`](../crates/openlife-profiles/src/honda.rs)）：
   - 以 `let mut profile = base();` 为起点，仅覆写差异字段。
   - 若未来 `base()` 开启了某项品牌共性参数而本车型不需要，在本函数中显式写回 `None` / `false` 即可。
   - 在注释中写清上游来源 commit/symbol 或实车依据。

```rust
pub(crate) const CHANNEL_20772122: &str = "20772122";

pub const fn hu_20772122() -> Profile {
    let mut profile = base();
    profile.channel = Some(CHANNEL_20772122);
    // 仅覆写该车型实车确认的差异字段，例如：
    profile.video.max_frame_bytes = Some(580_000);
    // 若 base() 未来开启了某字段而此车型需关闭，可显式重置：
    // profile.duplicate_down_window = None;
    profile
}
```

3. **在 `resolve()` 中注册精确匹配**（[`crates/openlife-profiles/src/lib.rs`](../crates/openlife-profiles/src/lib.rs)）：

```rust
pub fn resolve(channel: Option<&str>) -> Profile {
    match channel {
        Some(honda::CHANNEL_20772104) => honda::hu_20772104(),
        Some(honda::CHANNEL_20772122) => honda::hu_20772122(),
        _ => Profile::generic(),
    }
}
```

4. **补齐单元与回放测试**：
   - 在 [`crates/openlife-profiles/tests/profiles.rs`](../crates/openlife-profiles/tests/profiles.rs) 验证 `resolve(Some("20772122"))` 仅命中该渠道，邻近渠道号仍返回 `Profile::generic()`，且断线重连会创建全新的 `ProfileBehavior`。
   - 在对应行为测试（`tests/video.rs`、`tests/navigation.rs`、`tests/input.rs`、`tests/session.rs`）中用 `#[tokio::test(start_paused = true)]` 验证预期行为与状态隔离。

### 场景 B：将多个车型共有的策略提升到品牌基线（`<brand>::base()`）

1. **准入门槛**：只有当至少两款以上同品牌不同渠道号的车机在实车上验证了完全相同的共性限制（例如统一的路名长度限制），才适合从 `hu_<channel>()` 提升到 `<brand>::base()`。
2. **引入前缀匹配时的顺序规则**：如果该品牌确实能通过前缀稳定归类，请在 `resolve()` 中严格遵守**先精确、后前缀、最后兜底**的顺序：

```rust
pub fn resolve(channel: Option<&str>) -> Profile {
    match channel {
        // 1. 精确渠道号优先（包含需覆盖或退出品牌基线的特例型号）
        Some(honda::CHANNEL_20772104) => honda::hu_20772104(),
        // 2. 品牌前缀匹配（仅在确认前缀安全时添加）
        Some(ch) if ch.len() == 8 && (ch.starts_with("2077") || ch.starts_with("2083")) => {
            honda::base()
        }
        // 3. 标准默认基线兜底
        _ => Profile::generic(),
    }
}
```

3. **必测项**：在 `tests/profiles.rs` 中同时测试“命中前缀返回 `<brand>::base()`”、“精确型号覆写或关闭基线字段”，以及“其他前缀仍回落 `Profile::generic()`”。

### 场景 C：新增一个全新的汽车品牌（例如 `toyota` / `vw`）

1. 新建 `crates/openlife-profiles/src/<brand>.rs`，提供 `pub const fn base() -> Profile` 与至少一个已实车验证的 `pub const fn hu_<channel>() -> Profile`（若无品牌共性，则 `base()` 先直接返回 `Profile::generic()`）。
2. 在 [`crates/openlife-profiles/src/lib.rs`](../crates/openlife-profiles/src/lib.rs) 添加 `pub mod <brand>;`，并在 `resolve()` 中注册渠道匹配分支。
3. **先检查第 3.2 节列出的 3 处现有耦合点**：如果新品牌需要启用 `hud`（但路名格式或结束动作与本田不同）或需要蓝牙音乐保护，请先按下面的**场景 D** 把对应规则抽成 `Profile` 字段，再在新品牌中启用。
4. 新增该品牌及渠道号的测试覆盖（参考 `tests/profiles.rs` 与 `tests/session.rs`）。

### 场景 D：现有 `Profile` 字段无法表达，需要新增一种兼容能力

当遇到现有 `Profile` 字段无法描述的新兼容问题时，请按以下三步决定修改位置（目标：**修一个兼容性问题只改清晰的一处，不把复杂度扩散回多模块**）：

1. **判断是否属于宿主业务**：若涉及手机侧编解码、码率调控、蓝牙配对/AudioSession 路由、连接页面或跨通道音频仲裁，留在**宿主应用**（如 CatPlay），不放进 OpenLife。
2. **判断 `openlife-md` 是否缺少通用能力**：若需要新的协议执行能力（如新的计时点、传输/队列控制、回调通知），先在 `openlife-md` 的 `SessionBehavior` 添加**厂商无关**的通用方法（默认实现必须保持标准 CarLife 行为不变），并在 `openlife-md` 的单一会话循环中执行它（严禁在 `openlife-md` 中出现任何厂商名或渠道号）。
3. **在 `openlife-profiles` 声明字段并在唯一的 `ProfileBehavior` 中执行**：
   - 在 `Profile`（或 `VideoProfile` / `Hud`）中新增纯静态字段，在 `Profile::generic()` 中设默认关闭值（`None` / `false`）。
   - 在 `ProfileBehavior` 中读取 `self.profile.<field>` 执行行为，禁止为某个品牌或车型单独实现第二个 `SessionBehavior`。

**示例骨架**（演示如何将当前硬编码的蓝牙音乐保护参数化，以便另一个品牌复用）：

```rust
// 1) crates/openlife-profiles/src/lib.rs
pub struct Profile {
    pub channel: Option<&'static str>,
    pub protect_bluetooth_music: bool, // Profile::generic() 中为 false
    // ...其余字段
}

// 2) crates/openlife-profiles/src/behavior.rs
fn carlife_music(&self) -> bool {
    !(self.profile.protect_bluetooth_music && self.bluetooth_music)
}

// 3) crates/openlife-profiles/src/<new_brand>.rs
pub const fn hu_12345678() -> Profile {
    let mut profile = base();
    profile.channel = Some("12345678");
    profile.protect_bluetooth_music = true;
    profile
}
```

---

## 5. 验证与提交流程清单

在本地提交和发起 Pull Request 前，请按 CI 流程（[ci.yml](../.github/workflows/ci.yml)）完成全量检查：

```sh
cargo check --workspace --locked
cargo test --workspace --locked
cargo test -p openlife-md --no-default-features --locked
cargo test -p openlife-profiles --locked
```

提交前自查清单：

- [ ] `openlife-md` 中未出现任何品牌名称、渠道号或厂商特判。
- [ ] `Profile::generic()` 所有特例字段仍保持关闭（`None` / `false`），未命中任何渠道的车机行为不受影响。
- [ ] 所有新增配置项均为纯静态值，未向 `Profile` 引入运行态或新后台任务；所有测试使用虚拟时钟或内存流且无阻塞。
- [ ] 未在仓库中提交个人实车抓包或包含设备隐私标识的文件。
- [ ] 所有改动通过特性分支提交 PR 合入受保护的 `main` 分支。

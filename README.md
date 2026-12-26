English · [简体中文](README.zh-CN.md)

# openlife-rs

An unofficial Rust library for CarLife, independent of Baidu.

Documentation: [简体中文使用说明](README.zh-CN.md) · [Head-Unit Profiles & Three-Layer Override Guide (中文)](docs/profiles.md)

## Choosing a transport

A mobile-device (MD) session serves one head unit (HU). Supply the display settings,
optional signer and application callbacks through `Machine`, `Signer` and `Ports`.
The same session handles the handshake, media and input on each transport.

| Connection | Entry point | Ownership |
| --- | --- | --- |
| Linux FunctionFS | `openlife_md::Md::new(...).serve()` | The default Linux feature configures the gadget and serves successive connections. |
| Linux accessory | `openlife_usb::Accessory::open()` | The system provides `/dev/usb_accessory`. The library never changes gadget settings on this path. |
| TCP | `openlife_tcp::Listeners::bind(...)` then `accept(timeout)` | The MD listens and the HU connects with `openlife_tcp::connect`. Use a trusted network or an existing tunnel. |
| Duplex byte stream | `openlife_md::session::run(stream, ...)` | The caller supplies a stream with USB channel headers, such as `tokio::io::duplex`. |

Pass an accessory or an accepted TCP connection to
`openlife_md::session::run_transport(connection, &machine, signer, &ports).await`.
Create a fresh connection after disconnect. Set `default-features = false` on
`openlife-md` to build without the FunctionFS dependency. Only the original
`Md` entry point uses vehicle timestamps to set the system clock.

The accessory backend reserves an unused SIGUSR1 for interrupting blocking Linux
I/O. Drop both halves before reopening. If the application owns SIGUSR1, opening
the accessory fails without replacing the handler.

TCP uses seven independent streams on ports 7240, 8240, 9240, 9241, 9242,
9340 and 9440. Each carries inner messages only. A successful TCP send means
the message entered its channel queue. Video congestion returns `WouldBlock`
without blocking control traffic. Losing one stream ends the connection group.
A receive queue that stays full for two seconds also ends the group, so an
unresponsive consumer cannot hold the remaining sockets open indefinitely.
The library does not launch ADB or configure port forwarding.

## Handshake and authentication

The first valid `HU_PROTOCOL_VERSION` triggers the CarLife 2.0 phone greeting
in order: `MATCH_STATUS`, `FOREGROUND`, `SCREEN_ON`, then `MD_INFO`.
The MD calls `Delegate::session(true)` after the greeting. It reports five
modules for v1 or seven for v2 and later after 500 ms, then delivers
`SessionEvent::Ready`. Repeated versions and `HU_INFO` do not restart the greeting.
Each `HU_STATISTIC_INFO` triggers `MD_AUTHEN_RESULT`, `FEATURE_CONFIG_REQUEST`
and `CAR_DATA_SUBSCRIBE`, independently of `HU_INFO`.

Override `Delegate::mobile_identity` to supply a `proto::MobileIdentity`
once per connection. The MD uses the same identity for `MD_INFO` and authentication.

- For `2.0;<nonce>` with a nonempty nonce, the MD returns the lowercase hex
  digest of `MD5("CARLIFE" + brand + model + sdk + nonce)` using UTF-8.
  The [v2 challenge format](https://github.com/YegorkaPomidorka/headswap/tree/c531d54507fc512badfcce82034ef62d53f6cf6b) uses the SDK from string field 20 of `MD_INFO`. Only the second segment
  of the challenge supplies the nonce. No key is required.
- Other nonempty challenges use the caller's RSA `Signer`. If none is
  supplied, the MD leaves those challenges unanswered and continues the session.

## Protocol events and subscriptions

Implement `link::Delegate::event` to observe input, module control, mobile
subscriptions and vehicle reports. The callback runs on the session loop and
still observes raw input even when filtered by `SessionBehavior`. Override
`Input::panel_input(PanelInput)` to receive up to ten explicit touch contacts
(`TouchPhase`) and voice key press/release events (`PanelInput::VoiceKey(bool)`).
The default `Input::panel_input` forwards legacy two-slot touches and mapped
keys to `Input::press`, which is also used directly for `Command::KeyFrame`.
`InputEvent` preserves optional second coordinates, including (0, 0).
`PackedTouch` carries up to ten explicit pointer IDs with an Android action.
The decoder does not infer contacts or synthesize gestures.

Override `Delegate::state_changed(SessionState)` to observe synchronous changes
to `video_active`, `microphone_active`, and `prompt_active`, and
`Delegate::voice_released()` to be notified after local VR release writes
complete (including `VR_STOP` + `VR_AUDIO_INTERRUPT` after the 2 s `VR=0` delay
on normal half-duplex Ch5 playback end, or immediate `VR_STOP` on `End`,
re-listen, or preemption). A single assistant turn can fire `voice_released()`
more than once when capture and playback release separately; use
`Delegate::assistant_changed(None)` for turn completion.

Override `SessionBehavior::subscriptions` to opt into navigation (module 0) or
media metadata (module 2) at connection start—before `HU_STATISTIC_INFO` arrives.
A capability query reports the enabled sources.
START and STOP apply independently, including a START without a prior query.
The session exposes requested frequencies to the host. It does not schedule
updates from them. By default, navigation is disabled and media metadata
keeps its original unsolicited behavior. Audio streams are independent.

Use `HostCommand::Navigation` (`HostNavigation`) for route changes, turns,
`TurnPending(RouteId)` (keep the displayed card while suspending refresh/replay),
and `TurnHidden(RouteId)`. The session sends turns only while the HU has an
active turn-by-turn subscription. On route end or source change, the standard
and Honda profiles hide a displayed, subscribed turn (action 3, turn 24)
before sending `NAVI=0`. Ch4 can finish playing independently.
Select `TurnDetail::TimeSeconds` or `TurnDetail::Icon` for field 6. On
receive, `NextTurn::decode_time` and `NextTurn::decode_icon` select only
the requested wire type, including when both occur in one message.

Vehicle reports flow from HU to MD on channel 1 or 7.
`VehicleData` covers speed, GPS, gyroscope, acceleration and oil data.
Gear reporting remains unresolved.

## Session control

Each connection gets a fresh `SessionBehavior` from `Delegate::behavior`.
`ProfileBehavior::with_cached_channel` accepts the host's last persisted
channel ID as a profile hint without affecting `MD_AUTHEN_RESULT` or
`reported_channel`. The profile locks once at `Ready`; if a later
`ChannelId` resolves to a different profile, the session returns
`"profile mismatch after Ready; reconnect required"` so the host can save the
real channel and reconnect once.
The default `StandardBehavior` starts navigation prompts immediately, limits
keyframe requests to one attempt every two seconds while the screen stream is
open, and maps Ch1 `VR=1` to `Command::Siri` with 1500 ms VR echo suppression
and 500 ms cross-channel voice-key debounce (preserved across channel
identification). Custom behaviors can:

- Configure video sizing and recovery (`video_profile` / `VideoProfile` and
  `VideoRecovery`).
- Expire queued music PCM (`media_max_age`), protect Bluetooth audio sources
  (`feature_configs`, `carlife_music`), and defer Ch4 TTS until `NAVI` opens
  (`tts_requires_navi`).
- Filter physical inputs (`accept_input`), map/filter module controls
  (`module_command`, `accept_module_command`), and supply per-turn/per-call
  audio settings (`audio_profile`).
- Filter a copy of the current track and artwork (`filter_media`), return
  ordered actions from `on_event`, and schedule a monotonic deadline with
  `next_deadline`. Forward unhandled events to a per-connection
  `StandardBehavior` to retain its default actions.

Keep the `SessionHandle` passed to `Delegate::connected`. Navigation
(`HostCommand::Navigation`), assistant (`HostCommand::Assistant`), standalone
microphone (`HostCommand::Microphone(bool)`), call (`HostCommand::Call`), and
phone call state (`HostCommand::PhoneActive(bool)`) share one bounded FIFO
(capacity 8) and are exported by `openlife_md`.
Use `try_send` in callbacks and `send().await` outside the session loop.
Success means the command was queued. These commands wait until the initial
module list has been sent.

Every assistant turn begins with an explicit
`HostCommand::Assistant(AssistantCommand::Start { microphone })`, which freezes
the `AudioProfile` returned by `SessionBehavior::audio_profile()` for that turn.
Honda `20772104` defaults to `VrHalfDuplex` (Ch5). The generic profile and
Honda baseline default to `TtsHalfDuplex` (Ch4).
Starting with `microphone: false` does not claim VR ahead of time.

- `Microphone(bool)` sets capture demand within the active turn.
  In `TtsHalfDuplex` and `VrHalfDuplex`, requesting capture sends
  `MIC_START → VR=1`, closing capture sends `MIC_END → VR=0` and fires
  `voice_released`, a reply closes capture, and resuming capture stops playback.
  `VrFullDuplex` controls both directions independently at the protocol level,
  without guaranteeing real-device full duplex (the head unit may still mute
  playback while recording).
- In `TtsHalfDuplex`, `Reply` selects 16 kHz mono PCM16LE and
  `ReplyAt { rate }` selects another sample rate for a segment. Send
  `Data { timestamp_ms, data }` with timestamps relative to the reply. The first
  PCM packet ensures `NAVI=1` before opening Ch4 (sharing `NAVI` with an active
  route without releasing route ownership). During a segment, 700 ms of silence
  after the last confirmed write closes the player. More data reopens it at the
  same rate unless the host first sends a new `ReplyAt` or `Reply` (16 kHz).
- In `VrHalfDuplex`, `Reply` selects
  16 kHz mono PCM16LE and immediately closes and releases an active microphone
  (`MIC_END → VR=0`). Only the first valid PCM packet opens Ch5
  (`VR=1 → VR_INIT → VR_DATA`, with no extra `MIC_END` on a direct reply) and
  sets `reply_active` after the write completes. Empty replies send neither
  `VR_INIT` nor `VR_STOP`. On a normal `ReplyEnded` or `Finish` after PCM was
  played, Ch5 sends `VR=0`, waits 2 s, then sends `VR_STOP` and
  `VR_AUDIO_INTERRUPT` before firing `voice_released`. On a consecutive reply,
  the first PCM packet sends `VR=1 → VR_STOP → VR_INIT → VR_DATA`. Hard `End`,
  switching back to listening, and preemption send `VR_STOP` immediately instead
  of waiting. `TtsHalfDuplex` (Ch4) and `VrFullDuplex` are unchanged. This
  sequence follows Xiaomi CarWith captures and awaits in-car verification.
- Use `ReplyEnded` between segments and `Finish` after the final segment.
  OpenLife keeps an open Ch4 player for 1500 ms. Without an open player,
  teardown starts immediately. Use `End` to cancel immediately.
- After `Finish`, send `Start { microphone }` to listen or continue with
  `Reply` / `ReplyAt` and `Data`. A same-rate Ch4 reply can reuse the player.
  Navigation, recording and non-muted calls can interrupt the hold.
  After `Finish` enters the FIFO, a new prompt may start immediately. After
  a hard `End`, wait for `assistant_changed(None)`. When switching prompt
  sources, send the new `Navi::Format` before the first PCM packet.
- `Delegate::assistant_changed` reports the turn's frozen mode and locally
  confirmed capture and playback state. `None` follows the final teardown
  write. `Delegate::voice_released` may fire multiple times within a single turn
  as capture and playback release separately. After call takeover, wait for
  `call_changed(None)` before reopening normal streams. Clear state on
  `session(false)`.

For standalone capture outside an assistant turn or call, send
`HostCommand::Microphone(bool)`. It works alongside navigation prompts (`Navi`)
and reports through `Delegate::state_changed` and `Delegate::voice_released`.

The `Outlet` maintains bounded queues for video (8 frames, preserving keyframes),
music (`Media`, 28 frames + 2 control slots), navigation prompts (`Navi`,
8 frames + 2 control slots; supports sample-rate changes via `Navi::Format` and
holds Ch4 for 1500 ms after the last confirmed PCM write or `Navi::Ended`.
Same-format prompts reuse the player. Format changes, assistant starts and
non-muted calls can end the hold immediately), and
now-playing metadata (`NowPlaying`, 8 items). The session serves control,
ordered audio steps, and navigation prompts before alternating between music
and video. After `closed().await`, the outlet feeds are available for
reconnection.

The host selects the active phone and input streams, resolves competing
navigation and alert sources, and forwards valid PCM and assistant or call
intents. Retry commands rejected by a full FIFO in order.

`openlife-md` controls CarLife channel handoff, write order and playback tails.
Send `AssistantCommand::Start` directly to interrupt navigation. There is no
need to send `Navi::Ended` first or wait for `prompt_active` to clear.
`Navi::Ended` marks the end of prompt input and allows the player to drain.
Navigation and assistant turns leave Ch3 music running. Non-muted calls
preempt it. Local write confirmation does not guarantee audible output.

## Head-unit profiles (`openlife-profiles`)

`openlife-md` contains only the vendor-agnostic CarLife protocol and never
branches on manufacturer or channel IDs. Head-unit compatibility policies live
in `openlife-profiles` using a static three-layer override model:

1. `Profile::generic()` — baseline standard CarLife behavior (all quirks off).
2. `<brand>::base()` — shared defaults for a vehicle make (e.g. `honda::base()`).
3. `<brand>::hu_<channel>()` — model-specific overrides (e.g. `honda::hu_20772104()`).

`openlife_profiles::resolve(channel)` selects the profile from the
`HU_STATISTIC_INFO` channel string, and the single `ProfileBehavior` state
machine executes it per connection. Opt in from `Delegate::behavior()`:

```rust
use openlife_md::{SessionBehavior, Subscriptions};
use openlife_profiles::ProfileBehavior;

fn behavior(&self) -> Box<dyn SessionBehavior> {
    Box::new(
        ProfileBehavior::new(Subscriptions {
            navigation: true,
            media: false,
        })
        // Optional when the host routes music over Bluetooth:
        // .with_bluetooth_music()
        // Optional per-turn/per-call AudioProfile override:
        // .with_audio_config(|audio| {
        //     audio.call = openlife_profiles::CallMode::TtsMic;
        // })
    )
}
```

Currently built-in: Honda `20772104` (Civic 2021 / Honda CONNECT 3.0). See
[docs/profiles.md](docs/profiles.md) for the three-layer override rules, field
semantics, and a step-by-step guide to adding new brands or head-unit models.

## Call audio

Send `HostCommand::Call` over `SessionHandle` to drive a phone call.
`CallCommand::Start { microphone, muted }` selects `CallMode::Muted` when
`muted` is `true` (leaving the current audio owner untouched, e.g. for Bluetooth
calls) and otherwise freezes `SessionBehavior::audio_profile().call` (default
`CallMode::DownlinkOnly`) for that call. On `ProfileBehavior`, use
`with_audio_config(|audio| ...)` to override `AudioProfile` defaults for
subsequent turns and calls without affecting active ones.

| Mode | Downlink channel | PCM16LE format | Microphone |
| --- | --- | --- | --- |
| `DownlinkOnly` | Ch4 TTS | 16 kHz mono | Disabled |
| `MediaMic` | Ch3 Media | 48 kHz stereo | Independent |
| `TtsMic` | Ch4 TTS | 16 kHz mono | Independent |
| `VrDuplex` | Ch5 VR | 16 kHz mono | Shared VR channel |
| `Muted` | None | None | Disabled |

Request microphone capture only when the host recorder needs it. Capture uses
Ch5 VR at 16 kHz mono. Use `mode.playback_format()` for downlink
resampling. Even in duplex modes, real-device full duplex is not guaranteed by
the head unit.
The host sends `CallCommand::Microphone`, `CallCommand::Pcm` and `CallCommand::End`, while `openlife-md` controls the underlying channel and module sequencing.
`Delegate::call_changed(Some(mode))` fires when `Start` is accepted, before playback writes begin; on non-muted takeover of an active assistant turn, `call_changed(Some(mode))` precedes `assistant_changed(None)`, which follows assistant teardown and precedes call player `INIT`.
`call_changed(None)` fires after final local teardown writes complete.
Clear call state in `Delegate::session(false)` as well, since a disconnect can interrupt pending writes.
Non-muted calls take over ordinary media, prompt and voice audio, so wait for `call_changed(None)` before reopening normal streams.

Even when call audio stays on Bluetooth HFP, report active calls with
`session.try_send(HostCommand::PhoneActive(true))` and clear them with
`HostCommand::PhoneActive(false)` on hangup or when a phone disconnects
(retrying on a full FIFO before switching sources). Active calls block native
session acquisition, while CarLife-managed call audio is controlled
independently through `CallCommand`.

```rust
let start = CallCommand::Start {
    microphone: false,
    muted: false,
};
session.send(HostCommand::Call(start)).await?;
session.send(HostCommand::Call(CallCommand::Microphone(true))).await?;
session.send(HostCommand::Call(CallCommand::Pcm { timestamp_ms, data })).await?;
session.send(HostCommand::Call(CallCommand::End)).await?;
```

## Transport tracing (`openlife-trace`)

`openlife-trace` is an optional standalone crate shared by both MD and HU
endpoints. No other crate depends on it by default. It wraps any `Transport`
(or `Sender`) without session or UI dependencies.

- Construct `Diagnostics::new(Role::Md)` or `Diagnostics::new(Role::Hu)` and
  call `diagnostics.wrap(transport, mode, observer)` or `wrap_sender`. Choose
  `Mode::Usb` for a serial USB writer and `Mode::Tcp` for queued TCP writes.
- Implement `Observer` with synchronous, non-blocking callbacks.
  `Observer::raw_frame` borrows complete inner frames (including media) at
  `submitted` before send or `received` right after receipt. When
  `debug_enabled()` is true, `Observer::log` receives Chinese summary lines
  and `Observer::control` receives the original control payloads. The log hides
  heartbeats, progress updates and stream data unless `include_frequent()` is true.
- `Diagnostics::status(mode)` returns frame/byte counters and write timings.
  `Diagnostics::handshake()` exports a bounded raw Ch1 control transcript
  without redaction. Use `reset_handshake()` before the next connection.
- Ordinary TCP sends report `socket_queued`. USB and confirmed writes report
  `written` on local completion. Playback on the peer requires separate verification.

## Workspace

- `openlife-proto` defines framing, authentication, shared types and the
  `Transport`, `Receiver` and `Sender` interfaces.
- `openlife-md` runs the mobile-device protocol and re-exports `openlife-proto`.
- `openlife-profiles` provides static three-layer head-unit profiles and the
  unified `ProfileBehavior` state machine.
- `openlife-usb` provides Linux FunctionFS and accessory transports.
- `openlife-tcp` provides the listener and connector for either peer.
- `openlife-trace` provides optional transport tracing and diagnostics for both
  MD and HU endpoints (no default dependency).
- `openlife-hu` runs a [plaintext head unit](docs/hu-md-interop.md) over TCP, a duplex stream or [USB](docs/hu-md-interop.md#usb-receiver) with the `usb` feature.

Domain-grouped proto2 definitions in [`crates/openlife-proto/proto`](crates/openlife-proto/proto)
are adapted from the Apache-2.0 schemas in
[674809/carlife](https://github.com/674809/carlife/tree/f9522db31a5244b89a2f3f555b2e0ad882b48674/CarLife-Vehicle-Lib/LibSource/protobuf/proto)
and cross-checked against
[MeshHun/carlife_pc_tool](https://github.com/MeshHun/carlife_pc_tool/tree/966b0e67bffc4bf105f3d2df2ec68155a87c725c).
`openlife-proto` compiles them at build time into `openlife_proto::wire` with
`prost-build` and `protoc-bin-vendored`, so supported build hosts do not need a
system `protoc`. Outer framing and business validation remain handled separately.

## Verify on Linux

```sh
cargo check --workspace --locked
cargo test --workspace --locked
cargo test -p openlife-md --no-default-features --locked
```

The tests use memory streams, socket pairs and TCP loopback. They do not require
a USB device, a head unit or signing credentials.

## Origin & License

Derived from [`0x5e/cp2cl` (`crates/carlife-md`)](https://github.com/0x5e/cp2cl/tree/f73ed1614e980ba93d44fc96ad24471cd12e0734/crates/carlife-md) at commit `f73ed1614e980ba93d44fc96ad24471cd12e0734`.

Protocol references include the C++ schemas and Android sample in
[674809/carlife](https://github.com/674809/carlife/tree/f9522db31a5244b89a2f3f555b2e0ad882b48674),
the message IDs and codecs in
[MeshHun/carlife_pc_tool](https://github.com/MeshHun/carlife_pc_tool/tree/966b0e67bffc4bf105f3d2df2ec68155a87c725c)
and the touch and subscription formats in
[SadykovIV/Carlife_on_box](https://github.com/SadykovIV/Carlife_on_box/tree/d9397d90a1f32670f034eb07cdbe28d887a179d8).

Licensed under `GPL-3.0-or-later`. See [LICENSE](LICENSE) for details.

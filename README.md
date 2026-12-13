# openlife-rs

An unofficial Rust library for CarLife, independent of Baidu.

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

All transports follow the [HeadSwap phone handshake](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/android/app/src/main/java/com/yegorkapomidorka/headswap/Handshake.kt#L95-L135).
On the first valid `HU_PROTOCOL_VERSION`, the MD sends `MATCH_STATUS`,
`FOREGROUND`, `SCREEN_ON` and `MD_INFO` in order, without waiting for
`HU_INFO` or a channel ID. Repeated version messages do not restart the session.
The MD sends `FOREGROUND` again after the first `VIDEO_ENCODER_INIT_DONE`.

The host receives `Delegate::session(true)` once the transport accepts
`MD_INFO`. The MD schedules the initial `MODULE_STATUS` for 500 ms later.
To send navigation commands, retain the controller from `Delegate::navigation`
and wait for `Event::NavigationReady`. The session emits this event once the
transport accepts the module list.

Override `Delegate::mobile_identity` to supply a `proto::MobileIdentity`
once per connection. The MD uses the same identity for `MD_INFO` and authentication.

- For `2.0;<nonce>` with a nonempty nonce, the MD returns the lowercase hex
  digest of `MD5("CARLIFE" + brand + model + sdk + nonce)` using UTF-8.
  The SDK comes from string field 20 of `MD_INFO`. Only the second segment
  of the challenge supplies the nonce. No key is required.
- Other nonempty challenges use the caller's RSA `Signer`. If none is
  supplied, the MD leaves those challenges unanswered and continues the session.

## Protocol events and subscriptions

Implement `link::Delegate::event` to observe input, module control, mobile
subscriptions and vehicle reports. The callback runs on the session loop.
The existing primary touch and key mapping still calls `Input::press`.
`InputEvent` preserves optional second coordinates, including (0, 0).
`PackedTouch` carries up to ten explicit pointer IDs with an Android action.
The decoder does not infer contacts or synthesize gestures.

Override `Delegate::subscriptions` to opt into navigation (module 0) or
media metadata (module 2). A capability query reports the enabled sources.
START and STOP apply independently, including a START without a prior query.
The session exposes requested frequencies to the host. It does not schedule
updates from them. By default, navigation is disabled and media metadata
keeps its original unsolicited behavior. Audio streams are independent.

Use `Sink::next_turn(turn)` to publish one instruction while navigation is
subscribed. It returns the instruction as an error if there is no subscriber.
START does not replay old instructions. The application can publish its
current route in response to `Event::Subscription`. The bounded queue logs
any messages lost to a slow receiver.
Select `TurnDetail::TimeSeconds` or `TurnDetail::Icon` for field 6. On
receive, `NextTurn::decode_time` and `NextTurn::decode_icon` select only
the requested wire type, including when both occur in one message.

On `HU_STATISTIC_INFO`, the MD checks the HU's channel ID and sends
`MD_AUTHEN_RESULT`, an empty `FEATURE_CONFIG_REQUEST` and `CAR_DATA_SUBSCRIBE`,
including on protocol 2. Vehicle reports flow from HU to MD on channel 1 or 7.
`VehicleData` covers speed, GPS, gyroscope, acceleration and oil data.
Gear reporting remains unresolved.

## Optional media profiles

The MD engine works on its own. To opt in, keep an `openlife_quirks::Matcher`
in the application and implement this method on the session delegate.

```rust
fn policy_override(&self, channel: Option<&str>) -> openlife_md::PolicyPatch {
    self.matcher.resolve_patch(channel, self.host_patch)
}
```

`Matcher::default()` registers two exact matches. These settings affect
outgoing media metadata only.

| Profile ID | Channel | Artwork budget | Title and artist |
| --- | --- | --- | --- |
| `honda-20772104` | `20772104` | Empty field | 255 UTF-8 bytes each |
| `mazda-20622111` | `20622111` | 12,000 bytes | Unrestricted by profile |

The Honda profile follows the P2L media behavior for the observed channel.
The Mazda budget follows [HeadSwap ADR 0009](https://github.com/YegorkaPomidorka/headswap/blob/c531d54507fc512badfcce82034ef62d53f6cf6b/docs/adr/0009-usb-write-chunking-16k.md).
The host supplies images within the budget. Profiles do not resize images
or split packets.

Use `Matcher::empty()` for a custom registry. Register profiles with
`register`. Duplicate IDs, conflicting exact channels or prefixes, and
empty prefixes are errors. A manual selection with `set_manual(Some(id))`
applies before the channel arrives. Use `set_manual(None)` to resume automatic
selection by exact channel, then longest prefix. An unmatched channel keeps
the host patch.

The MD session applies defaults, the selected profile, the host patch and
the latest `Delegate::policy_updates` snapshot in that order. For text limits,
omit a JSON field to inherit, use `null` to remove a lower limit, or use a
byte count to set one. Zero sends an empty string. For artwork, both missing
and `null` inherit, and zero disables images. The artwork cap is 30 KiB.
Only outgoing text is shortened. The host report retains the original text.

### 0.1.0 API migration

`Policy` and `PolicyPatch` are now `#[non_exhaustive]`. External callers
must replace struct literals with `new()` or `default()` and setters, and
use `..` in destructuring patterns.

```rust
use openlife_md::{Override, PolicyPatch};

let host_patch = PolicyPatch::new()
    .with_max_artwork_bytes(16 * 1024)
    .with_max_title_bytes(Override::Disabled);
```

## Workspace

- `openlife-proto` defines framing, authentication, shared types and the
  `Transport`, `Receiver` and `Sender` interfaces.
- `openlife-md` runs the mobile-device protocol and re-exports the shared API.
- `openlife-quirks` supplies optional static profiles without enabling FunctionFS.
- `openlife-usb` provides Linux FunctionFS and accessory transports.
- `openlife-tcp` provides the listener and connector for either peer.
- `openlife-hu` is reserved for the head-unit protocol engine.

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

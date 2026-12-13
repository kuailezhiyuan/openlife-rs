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

## Workspace

- `openlife-proto` defines framing, authentication, shared types and the
  `Transport`, `Receiver` and `Sender` interfaces.
- `openlife-md` runs the mobile-device protocol and re-exports the shared API.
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

Licensed under `GPL-3.0-or-later`. See [LICENSE](LICENSE) for details.

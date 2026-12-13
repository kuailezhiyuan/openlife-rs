# openlife-rs

An unofficial Rust library for CarLife. This baseline splits the upstream mobile-device library into three crates. The project is not affiliated with Baidu.

## Workspace

- `openlife-proto` contains shared framing, protobuf fields, authentication, media, playback and input types. It has no Linux or USB device dependencies.
- `openlife-md` implements the mobile-device side on Linux, including session handling and USB transport. It exports `Md` and `Ports` and re-exports the shared API.
- `openlife-hu` is an empty placeholder for the head-unit side.

## Build and test on Linux

```bash
cargo check --workspace
cargo test --workspace
```

## Origin & License

Derived from [`0x5e/cp2cl` (`crates/carlife-md`)](https://github.com/0x5e/cp2cl/tree/f73ed1614e980ba93d44fc96ad24471cd12e0734/crates/carlife-md) at commit `f73ed1614e980ba93d44fc96ad24471cd12e0734`.

Licensed under `GPL-3.0-or-later`. See [LICENSE](LICENSE) for details.

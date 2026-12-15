# OpenLife HU Web

Run from this directory with Rust and libusb. The HTML is embedded in the binary.

```sh
# One attached USB accessory
cargo run --locked -- --usb
# Switch a single attached Android phone into AOA mode and retry while waiting
cargo run --locked -- --usb --aoa --retry
# Use Baidu AOA identity (manufacturer="Baidu", model="CarLife") for phones that filter on it
cargo run --locked -- --usb --aoa-baidu
# Log wire-level CarLife RX/TX messages and allow non-MD5 conversion boxes
cargo run --locked -- --usb --aoa-baidu --lenient-auth --trace
# A supported box or phone selected by serial (temporarily disconnects ADB)
cargo run --locked -- --usb "$(adb -d get-serialno)"
# A TCP MD on a trusted network, or discovered via UDP 7999 CarlifeHost beacon
cargo run --locked -- --host 192.168.1.20
cargo run --locked -- --discover
```

Open `http://127.0.0.1:8080` in a browser with H.264 WebCodecs support and
click 连接. Only one page can drive the device. Changing the version reconnects
the session. Use 2.0 for CatPlay USB. TCP defaults to 4.2. All three versions
use plaintext. The page plays 16-bit little-endian PCM and displays decoded FPS.

Action3 sends up to ten contacts. Action and Legacy send up to two. Gesture
sends discrete clicks, double clicks and long presses. The MD decides which
messages to act on. Touch input controls the connected device.

This unpublished workspace has its own lockfile and target directory. Run
`cargo test --locked` here separately from the repository's core tests.

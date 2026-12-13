# Plaintext head unit

On TCP, the phone (MD) listens on all seven ports. The head unit (HU) connects to
it. Use a trusted network. Anyone can send a discovery beacon, and the v2 MD5
exchange uses public identity fields. Neither establishes trust or encrypts media.

## Receive video

Start a compatible plaintext MD, then replace the example address with its IP.
The receiver writes raw Annex B video to stdout and diagnostics to stderr.

```sh
cargo run --locked -p openlife-hu --example receiver -- --host 192.168.1.20 > video.h264
cargo run --locked -p openlife-hu --example receiver -- --discover | ffplay -f h264 -i -
```

Discovery waits ten seconds for an exact `CarlifeHost` datagram on IPv4 UDP
7999 and uses the first sender's IP. OpenLife's TCP listeners alone do not
advertise. Use `--host` with those listeners. The example ends on disconnect
or output failure. A slow player can fill the eight-frame queue and end capture.

## USB receiver

Enable `usb` to use the libusb host backend. With a single USB-connected
ADB box, select its serial before switching to accessory mode. ADB can drop
briefly during re-enumeration. The receiver itself does not invoke ADB.

```sh
cargo run --locked -p openlife-hu --features usb --example receiver -- --usb "$(adb -d get-serialno)" | ffplay -loglevel warning -fflags nobuffer -flags low_delay -probesize 32 -f h264 -i -
```

For a device already in accessory mode, omit the serial if it is the only
accessory. This also works with the OpenLife FunctionFS gadget.

```sh
cargo run --locked -p openlife-hu --features usb --example receiver -- --usb > video.h264
cargo test --locked -p openlife-hu --features usb --all-targets
```

Only an explicit serial enables the AOA switch from `1d6b:0104`. The host
claims the `ff/ff/00` interface of `18d1:2d00` or `18d1:2d01` and leaves the
ADB interface alone. Stopping the host leaves the box in accessory mode.
The USB example requests plaintext 2.0. A persistent box may retain the last
session after the player exits. With `Config::resume_usb` enabled, a missing
version reply triggers one PAUSE and VERSION retry after two seconds.

## Embed the HU

[The interoperability test](../crates/openlife-hu/tests/interop.rs) wires both
session loops together. `openlife_hu::run` takes a transport supporting
`send_confirmed`, a `Config`, a command receiver and a nonblocking event sink.
The defaults request plaintext 4.2, channel `20000002` and 1280×720 at 30 fps.
`Ready` reports the agreed format after the HU checks the mobile proof, channel
acceptance and encoder reply, then writes START. `Video` carries the encoded
bytes and wire timestamp. Handle `Audio` format and control messages even
before `Ready`. The application supplies its own decoders and playback.

Send `Input`, `Pause` and `Resume` through the command channel. Closing it
after startup ends the session. The HU waits for local writes to finish.
Peer processing is asynchronous. Create a new transport for the next session.

## Reproduce the checks

```sh
cargo test --locked -p openlife-hu
cargo test --locked -p openlife-hu --example receiver
cargo test --locked -p openlife-tcp --test loopback
```

The tests exercise 2.0 and 4.2 on an eight-byte duplex stream and 3.0 on
seven loopback sockets. They check the video bytes, audio format and PCM,
key input, pause/resume and session teardown. The video fixture is one green
1280×720 IDR generated with FFmpeg's color source and libx264. Repeating it
tests framing and continuity. It cannot establish motion quality or latency.

For an independent Honda HU, check out [HeadSwap](https://github.com/YegorkaPomidorka/headswap/tree/8297ac010100329661ef09d5d016c6bc5ff81918/pc-headunit)
with its Python dependencies. Leave ports 7240, 8240, 9240–9242, 9340 and
9440 free on localhost. The test runs the specified script and prints the
capture directory. It checks authentication, touch down/up, paused output,
resumption and the captured H.264 bytes.

```sh
HEADSWAP_HU=/path/to/pc-headunit/carlife_hu.py cargo test --locked -p openlife-hu --test interop headswap -- --ignored --nocapture
```

## Peer differences

- HeadSwap's Honda configuration works in plaintext at 4.2. A higher version
  alone does not imply content encryption.
- Select legacy 3.0 in [WheelPlay](https://github.com/fython/wheelplay/tree/d4398b9550b0144931293f14c81d179996b5f3aa/common/src/main/java/moe/feng/wheelplay/carlife).
  Auto mode tries Xiaomi 4.1 and falls back on version rejection. OpenLife MD
  accepts the version but lacks the encrypted exchange. The Java session core
  was exercised on loopback, independently of the Android UI.
- WheelPlay sends an empty `0x20002` on CMD. The TCP reader accepts exactly
  `00 00 00 00 00 02 00 02` there. Other channel mismatches remain errors.
  WheelPlay's single-point down/up events reach `Delegate::event` as
  `InputEvent::Point`. The legacy `Input::press` mapping handles primary
  `Action` touches and supported keys.

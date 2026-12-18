# OpenLife HU Web

Run from this directory with Rust and libusb. The HTML is embedded in the binary.

```sh
# Zero-argument startup (defaults to USB AOA plug-and-play + retry; switch USB / UDP 7999 / TCP IP in the browser)
cargo run --locked
# Optional CLI overrides (all modes can still be switched dynamically in the web UI):
cargo run --locked -- --usb "$(adb -d get-serialno)"
cargo run --locked -- --host 192.168.1.20
cargo run --locked -- --discover
# Log wire-level CarLife RX/TX control messages and allow non-MD5 conversion boxes
cargo run --locked -- --lenient-auth --trace
```

Open `http://127.0.0.1:8080` in a browser with H.264 WebCodecs support and
click 连接. Only one page can drive the device. Changing the version reconnects
the session. Use 2.0 for CatPlay USB. TCP defaults to 4.2. All three versions
use plaintext. The page plays 16-bit little-endian PCM and displays decoded FPS.

Action3 sends up to ten contacts. Action and Legacy send up to two. Gesture
sends discrete clicks, double clicks and long presses. The MD decides which
messages to act on. Touch input controls the connected device.

## 样本选择、TBT 订阅、语音与时间线录制

- **样本下拉框**：
  - `通用 · 20029999 (1280×720)`：现有默认通用车机配置。
  - `本田 · 20772104 (1024×768)`：按 `docs/headswap-honda-20772104.md` §7 实车启动抓包配置 `channel=20772104`、`version_name=1.1.0`、空厂商/型号、`1024×768@30fps`，并在 `HU_INFO`/`HU_STATISTIC_INFO` 之前先发送 `HU_DATA_SUBSCRIBE([0])` 查询 TBT 导航能力。
  - **原实车样本 vs CarWith 兼容调整**：原实车样本为协议 `2.0` 明文；连接小米 CarWith 时可通过版本选择器切到 `自动协商 (auto)` 或 `4.1 · RSA+AES 加密`（附带 `CONTENT_ENCRYPTION=1`、`CONNECT_TYPE=2`、`USB_MTU=16384`），手机端仍可能协商回 `1280×720@30fps`。
- **TBT 与语音控制**：连接后可通过底部 `查询TBT`、`订阅TBT`、`停TBT` 手动触发 `HU_DATA_SUBSCRIBE*([0])`；`语音键` 发送方向盘 `KEY_VR_START (0x21)`；`测试麦1s` 发送 16kHz 单声道测试音频，`实时麦` 通过浏览器麦克风上行 `VR_MIC_DATA (0x00058001)`。
- **双向时间线录制与导出**：会话自动在内存录制解密后的双向协议时间线（含微秒相对时间 `at_us`、序号 `seq`、方向、`MODULE_STATUS`、`DATA_SUBSCRIBE*`、`NEXT_TURN` 全部字段含空路名、Ch4 TTS 与 Ch5 VR 的格式及每包 `DATA` 时间戳/长度/首末包标记），默认脱敏设备标识、密钥及原始音视频字节。点击 `导出时间线`（或访问 `GET /timeline`）下载 JSON。

This unpublished workspace has its own lockfile and target directory. Run
`cargo test --locked` here separately from the repository's core tests.

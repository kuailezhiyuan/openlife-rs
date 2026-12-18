# CarLife Protocol Coverage & Gap Matrix (M0 / M1)

This document records the M0 protocol inventory for `openlife-proto`, `openlife-hu`, and `openlife-md`, cross-referenced against:

- **CarLifeVehicleLib** (`674809/carlife` `f9522db3` — `EPackageHeadType` / `CommonParams.java`)
- **HyperCar** (`fw867/hypercar` `f35a6531` — CarLife HU for system CarLife+ 3.0/3.2 and Xiaomi CarWith 4.1)
- **HeadSwap** (`YegorkaPomidorka/headswap` `8297ac01` — Honda 4.2 plaintext HU)
- **WheelPlay** (`fython/wheelplay` `d4398b95` — Android CarLife HU)

> **M1 Status**: Single-session driven architecture for `openlife-hu` was completed in `be57132` (`crates/openlife-hu/src/session.rs`), removing the shared event `Mutex` and intermediate packet queue while keeping confirmed writes non-blocking for incoming frames.

---

## 1. Channels & Wire Framing

| Channel | Name | TCP Port | Standard Header | CarWith DATA Variant | Max Body | Notes |
|---|---|---|---|---|---|---|
| `1` | `CMD` | `7240` | 8 bytes (`[2B len][2B 0][4B svc]`) | — | 40 KB | Control & protobuf messages. WheelPlay sends empty `0x0002_0002` (`VIDEO_HEARTBEAT`) on `CMD`. |
| `2` | `VIDEO` | `8240` | 12 bytes (`[4B len][4B ts][4B svc]`) | — | 600 KB | H.264 Annex B frames & heartbeat. |
| `3` | `MEDIA` | `9240` | 12 bytes | — | 100 KB | Media audio init, pause/resume/stop, PCM. |
| `4` | `TTS` | `9241` | 12 bytes | — | 50 KB | Navigation TTS init, end, PCM. |
| `5` | `VR` | `9242` | 12 bytes | — | 50 KB | Bidirectional voice assistant PCM & mic uplink. |
| `6` | `TOUCH` / `CTRL` | `9340` | 8 bytes | — | 10 KB | Touch events & hard keys. |
| `7` | `VEHICLE` / `DATA` | `9440` | 12 bytes (`Channel7Mode::Vehicle12`) | 8 bytes (`Channel7Mode::Data8`) | `65535` B | Standard CarLife / PC HU `car_data_sender` uses 12-byte headers with `0x1800f..=0x18013`, `0x18029`, `0x10029`. CarWith uses 8-byte command-style headers carrying `0x10030` (`NEXT_TURN`), `0x10047` (`NAVI_ASSISTANT_INFO`), etc. |

---

## 2. Service Message Inventory

### 2.1 Command Channel (`CMD = 1`, `HU -> MD`)

| Service ID | Constant | Proto / Payload | `openlife-proto` | `openlife-hu` | `openlife-md` | Source / Dialect Notes |
|---|---|---|---|---|---|---|
| `0x0001_8001` | `HU_PROTOCOL_VERSION` | `CarlifeProtocolVersion` (major, minor) | ✅ | ✅ | ✅ | All versions |
| `0x0001_8003` | `HU_INFO` | `CarlifeDeviceInfo` | ✅ | ✅ | ✅ | All versions |
| `0x0001_8005` | `HU_BT_PAIR_INFO` | BT pair info | 🟡 Name only | ❌ | ❌ | CarLifeVehicleLib |
| `0x0001_8007` | `HU_VIDEO_ENCODER_INIT` | `CarlifeVideoEncoderInfo` | ✅ | ✅ | ✅ | All versions |
| `0x0001_8009` | `HU_VIDEO_ENCODER_START` | Empty | ✅ | ✅ | ✅ | All versions |
| `0x0001_800A` | `HU_VIDEO_ENCODER_PAUSE` | Empty | ✅ | ✅ | ✅ | All versions |
| `0x0001_800B` | `HU_VIDEO_ENCODER_RESET` | Empty | ✅ | ⏳ M4 | ✅ | Keyframe / encoder reset |
| `0x0001_800C` | `HU_VIDEO_ENCODER_FRAME_RATE_CHANGE` | `CarlifeVideoFrameRate` | ✅ | ⏳ M4 | ✅ | Dynamic FPS |
| `0x0001_800E` | `HU_PAUSE_MEDIA` | Empty | 🟡 Name only | ❌ | ❌ | CarLifeVehicleLib |
| `0x0001_800F` | `HU_CAR_VELOCITY` | `CarlifeCarSpeed` | ✅ | ⏳ M7 | ✅ | Vehicle speed |
| `0x0001_8010` | `HU_CAR_GPS` | `CarlifeCarGps` (25 varint fields) | ✅ | ⏳ M7 | ✅ | Vehicle GPS |
| `0x0001_8011` | `HU_CAR_GYROSCOPE` | `CarlifeGyroscope` | ✅ | ⏳ M7 | ✅ | Vehicle gyroscope |
| `0x0001_8012` | `HU_CAR_ACCELERATION` | `CarlifeAcceleration` | ✅ | ⏳ M7 | ✅ | Vehicle acceleration |
| `0x0001_8013` | `HU_CAR_OIL` | `CarlifeOil` | ✅ | ⏳ M7 | ✅ | Vehicle fuel/oil |
| `0x0001_801D` | `HU_LAUNCH_MODE_NORMAL` | Empty | 🟡 Name only | ❌ | ❌ | HyperCar / CarLife+ home screen |
| `0x0001_801E` | `HU_LAUNCH_MODE_PHONE` | Empty | 🟡 Name only | ❌ | ❌ | HyperCar / CarLife+ |
| `0x0001_801F` | `HU_LAUNCH_MODE_MAP` | Empty | 🟡 Name only | ❌ | ❌ | HyperCar / CarLife+ |
| `0x0001_8020` | `HU_LAUNCH_MODE_MUSIC` | Empty | 🟡 Name only | ❌ | ❌ | HyperCar / CarLife+ |
| `0x0001_8025` | `HU_GO_TO_FOREGROUND` | Empty | ✅ | ⏳ M6 | ✅ | Bring phone app to foreground |
| `0x0001_8027` | `HU_STATISTIC_INFO` | `CarlifeStatisticsInfo` | ✅ | ✅ | ✅ | Statistics exchange |
| `0x0001_8028` | `HU_MODULE_CONTROL` | `CarlifeModuleStatus` | ✅ | ⏳ M6 | ✅ | Module control |
| `0x0001_8029` | `HU_GEAR_INFO` | `CarlifeGearInfo` | 🟡 Name + frame | ❌ | ❌ | Sent on CMD or VEHICLE |
| `0x0001_8032` | `HU_CAR_DATA_SUBSCRIBE_DONE` | `CarlifeVehicleInfoList` | ✅ | ⏳ M7 | ✅ | Vehicle subscription ack |
| `0x0001_8043` | `HU_DATA_SUBSCRIBE` | Empty | ✅ | ⏳ M7 | ✅ | Request CarLife data list |
| `0x0001_8045` | `HU_DATA_SUBSCRIBE_START` | `CarlifeSubscribeMobileCarLifeInfoList` | ✅ | ⏳ M7 | ✅ | Start CarLife data sub |
| `0x0001_8046` | `HU_DATA_SUBSCRIBE_STOP` | `CarlifeSubscribeMobileCarLifeInfoList` | ✅ | ⏳ M7 | ✅ | Stop CarLife data sub |
| `0x0001_8048` | `HU_AUTHEN_REQUEST` | `CarlifeAuthenRequest` | ✅ | ✅ | ✅ | MD5 challenge nonce |
| `0x0001_804A` | `HU_AUTHEN_RESULT` | `CarlifeAuthenResult` | ✅ | ✅ | ✅ | HU auth verdict |
| `0x0001_804C` | `HU_MD_AUTH_RESULT_ACK` | Empty / status | ✅ (M0.2) | ⏳ M3 | ❌ | HyperCar 3.2/4.1 admission ack |
| `0x0001_8052` | `HU_FEATURE_CONFIG_RESPONSE` | `CarlifeFeatureConfigList` | ✅ | ⏳ M3 | ✅ | Feature config response |
| `0x0001_8055` | `HU_ERROR_CODE` | `CarlifeConnectException` | ✅ | ⏳ M6 | ❌ | Error code |
| `0x0001_8056` | `HU_VIDEO_ENCODER_JPEG` | Empty | 🟡 Name only | ❌ | ❌ | CarLifeVehicleLib |
| `0x0001_806B` | `HU_RSA_PUBLIC_KEY` | RSA public key | ✅ (M0.2) | ⏳ M3 | ❌ | HyperCar 4.1 `CONTENT_ENCRYPTION` |
| `0x0001_806D` | `HU_AES_ACK` | Empty / ack | ✅ (M0.2) | ⏳ M3 | ❌ | HyperCar 4.1 `CONTENT_ENCRYPTION` |
| `0x0001_8078` | `HU_THEME_CHANGE` | `CarlifeThemeChange` (`themeModes`: 0=light, 1=night) | ✅ (M0.2) | ⏳ M6 | ❌ | HyperCar day/night theme |
| `0x0001_8097` | `HU_VEHICLE_FOREGROUND` | Empty | ✅ | ❌ | ✅ | Vehicle foreground signal |

### 2.2 Command Channel (`CMD = 1`, `MD -> HU`)

| Service ID | Constant | Proto / Payload | `openlife-proto` | `openlife-hu` | `openlife-md` | Source / Dialect Notes |
|---|---|---|---|---|---|---|
| `0x0001_0002` | `MATCH_STATUS` | `CarlifeProtocolVersionMatchStatus` | ✅ | ✅ | ✅ | All versions |
| `0x0001_0004` | `MD_INFO` | `CarlifeDeviceInfo` | ✅ | ✅ | ✅ | Note: HyperCar allows early `MD_INFO` & partial fields in 3.0/3.2 |
| `0x0001_0008` | `VIDEO_ENCODER_INIT_DONE` | `CarlifeVideoEncoderInfo` | ✅ | ✅ | ✅ | All versions |
| `0x0001_000D` | `VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE` | `CarlifeVideoFrameRate` | ✅ | ⏳ M4 | ✅ | Dynamic FPS ack |
| `0x0001_0018` | `SCREEN_ON` | Empty | ✅ | ⏳ M6 | ✅ | Screen on |
| `0x0001_0019` | `SCREEN_OFF` | Empty | 🟡 Name only | ❌ | ❌ | CarLifeVehicleLib |
| `0x0001_001B` | `FOREGROUND` | Empty | ✅ | ⏳ M6 | ✅ | Phone app foreground |
| `0x0001_001C` | `BACKGROUND` | Empty | 🟡 Name only | ❌ | ❌ | CarLifeVehicleLib |
| `0x0001_0021` | `GO_TO_DESKTOP` | Empty | ✅ | ⏳ M6 | ✅ | Return to desktop |
| `0x0001_0023` | `MIC_RECORD_END` | Empty | ✅ | ⏳ M5 | ✅ | Stop mic recording |
| `0x0001_0024` | `MIC_RECOG_START` | Empty | ✅ | ⏳ M5 | ✅ | Start mic recording |
| `0x0001_0026` | `MODULE_STATUS` | `CarlifeModuleStatusList` | ✅ | ⏳ M6 | ✅ | Module states |
| `0x0001_0030` | `NEXT_TURN` | `CarlifeNaviNextTurnInfo` | ✅ | ⏳ M6 | ✅ | Also arrives on DATA (`9440`) in CarWith; includes short `action=3` hide `[0x08, 0x03]` |
| `0x0001_0031` | `CAR_DATA_SUBSCRIBE` | Empty | ✅ | ⏳ M7 | ✅ | Request vehicle capabilities |
| `0x0001_0033` | `CAR_DATA_SUBSCRIBE_START` | `CarlifeVehicleInfoList` | ✅ | ⏳ M7 | ✅ | Start vehicle telemetry |
| `0x0001_0034` | `CAR_DATA_SUBSCRIBE_STOP` | `CarlifeVehicleInfoList` | ✅ (M0.2) | ⏳ M7 | ❌ | Stop vehicle telemetry |
| `0x0001_0035` | `MEDIA_INFO` | `CarlifeMediaInfo` / `CarlifeMediaInfoList` | ✅ | ⏳ M6 | ✅ (enc) | Direct item or wrapped list |
| `0x0001_0036` | `MEDIA_PROGRESS_BAR` | `CarlifeMediaProgressBar` | ✅ | ⏳ M6 | ✅ | Playback position |
| `0x0001_0044` | `DATA_SUBSCRIBE_DONE` | `CarlifeSubscribeMobileCarLifeInfoList` | ✅ | ⏳ M7 | ✅ | CarLife data sub ack |
| `0x0001_0047` | `NAVI_ASSISTANT_INFO` | Assistant guidance payload | ✅ (M0.2) | ⏳ M6 | ❌ | HyperCar `0x10047` |
| `0x0001_0049` | `MD_AUTHEN_RESPONSE` | `CarlifeAuthenResponse` | ✅ | ✅ | ✅ | MD5 challenge answer |
| `0x0001_004B` | `MD_AUTHEN_RESULT` | `CarlifeAuthenResult` | ✅ | ✅ | ✅ | MD auth verdict |
| `0x0001_004C` | `GO_TO_FOREGROUND_RESPONSE` | Empty | ✅ | ⏳ M6 | ✅ | Foreground response |
| `0x0001_0051` | `FEATURE_CONFIG_REQUEST` | `CarlifeFeatureConfigList` | ✅ | ⏳ M3 | ✅ | Feature config request |
| `0x0001_0059` | `MD_EXIT` | Empty | ✅ (M0.2) | ⏳ M3/M6 | ❌ | HyperCar mobile exit notice |
| `0x0001_006A` | `MD_RSA_KEY_REQUEST` | Empty | ✅ (M0.2) | ⏳ M3 | ❌ | HyperCar 4.1 `CONTENT_ENCRYPTION` |
| `0x0001_006C` | `MD_AES_SEED` | RSA-encrypted AES seed | ✅ (M0.2) | ⏳ M3 | ❌ | HyperCar 4.1 `CONTENT_ENCRYPTION` |
| `0x0001_006E` | `MD_ENCRYPT_READY` | Empty | ✅ (M0.2) | ⏳ M3 | ❌ | HyperCar 4.1 `CONTENT_ENCRYPTION` |

### 2.3 Media, Video, TTS, VR, and Touch Channels

| Channel | Service ID | Constant | Direction | `openlife-proto` | `openlife-hu` | `openlife-md` |
|---|---|---|---|---|---|---|
| `VIDEO (2)` | `0x0002_0001` | `VIDEO_DATA` | MD -> HU | ✅ | ✅ | ✅ |
| `VIDEO (2)` | `0x0002_0002` | `VIDEO_HEARTBEAT` | Both | ✅ | ✅ | ✅ |
| `MEDIA (3)` | `0x0003_0001` | `MEDIA_INIT` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `MEDIA (3)` | `0x0003_0002` | `MEDIA_STOP` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `MEDIA (3)` | `0x0003_0003` | `MEDIA_PAUSE` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `MEDIA (3)` | `0x0003_0004` | `MEDIA_RESUME_PLAY` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `MEDIA (3)` | `0x0003_0005` | `MEDIA_SEEK_TO` | MD -> HU | 🟡 Name only | ❌ | ❌ |
| `MEDIA (3)` | `0x0003_0006` | `MEDIA_DATA` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `TTS (4)` | `0x0004_0001` | `NAVI_TTS_INIT` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `TTS (4)` | `0x0004_0002` | `NAVI_TTS_END` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `TTS (4)` | `0x0004_0003` | `NAVI_TTS_DATA` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `VR (5)` | `0x0005_0002` | `VR_INIT` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `VR (5)` | `0x0005_0003` | `VR_DATA` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `VR (5)` | `0x0005_0004` | `VR_STOP` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `VR (5)` | `0x0005_0005` | `VR_MODULE_STATUS` | MD -> HU | ✅ | 🟡 Raw event | ✅ |
| `VR (5)` | `0x0005_8001` | `VR_MIC_DATA` | HU -> MD | ✅ | ⏳ M5 | ✅ |
| `TOUCH (6)` | `0x0006_8001..800E` | `TOUCH_*` / `TOUCH_HARD_KEY` | HU -> MD | ✅ | ✅ | ✅ |

---

## 3. Dialect & Handshake Differences (For M3)

| Aspect | 2.0 / 3.0 Plain | 3.2 Plain | 4.1 Content Encryption (CarWith) | 4.2 Plain (Honda / HeadSwap) |
|---|---|---|---|---|
| MD5 Challenge (`0x18048`/`0x10049`) | Optional / skipped in System 3.0 | Optional / `CarLife_1.0.0` check | Required | Required |
| Content Key Exchange (`0x1006A`..`0x1006E`) | None | None | RSA + AES seed exchange | None |
| Early `MD_INFO` before `MATCH_STATUS` | Seen in HyperCar 3.0 | Seen in HyperCar 3.2 | No | No |
| `HU_MD_AUTH_RESULT_ACK` (`0x1804C`) | No | Yes | Yes | No |
| TCP Channel Setup | All 7 or staged | Staged (`CMD` -> `VIDEO` -> others) | Staged (7 channels owned) | All 7 |
| Channel 7 (`9440`) Header | 12-byte `VEHICLE` | 12-byte `VEHICLE` | 8-byte `DATA` | 12-byte `VEHICLE` |

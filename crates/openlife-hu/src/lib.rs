//! Plaintext CarLife head unit. The caller owns rendering and audio playback.
pub mod probe;
mod session;
pub use session::run;

use openlife_proto::{
    proto, Chunk, DeviceInfo, InputEvent, Message, StatisticInfo, VehicleData, VideoEncoderInfo,
};
use std::{borrow::Cow, sync::Arc, time::Duration};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceDirection {
    Tx,
    Rx,
}

/// Decrypted protocol frame observed by `Session`.
#[derive(Debug, Clone)]
pub struct TraceEntry {
    pub direction: TraceDirection,
    pub at_us: u64,
    pub channel: u32,
    pub service_type: u32,
    pub timestamp_ms: Option<u32>,
    pub body: Vec<u8>,
}

/// Protocol handshake dialect for the head unit session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HandshakeDialect {
    /// Standard CarLife 2.0 / 3.0 / 4.2 handshake with MD5 v2 challenge.
    #[default]
    Standard,
    /// System CarLife+ 3.0 plaintext: skips MD5 challenge and tolerates partial `MD_INFO`.
    SystemPlain30,
    /// System CarLife+ 3.2 plaintext: skips MD5 challenge, acknowledges `MD_AUTHEN_RESULT`
    /// with `HU_MD_AUTH_RESULT_ACK`, and tolerates partial `MD_INFO`.
    SystemPlain32,
    /// Xiaomi CarWith 4.1 content encryption: MD5 challenge + admission ack +
    /// RSA-2048 / AES-ECB key exchange (`0x1006A`..`0x1006E`).
    CarWithEncrypted41,
}

/// Optional head-unit Bluetooth descriptor fields carried in `HU_FEATURE_CONFIG_RESPONSE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtFeatureConfig {
    pub audio_support: bool,
    pub name: Cow<'static, str>,
    pub mac: Cow<'static, str>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub version: (i32, i32),
    pub dialect: HandshakeDialect,
    pub device: DeviceInfo,
    pub statistics: StatisticInfo<'static>,
    pub features: Vec<(Cow<'static, str>, i32)>,
    pub bt_features: Option<BtFeatureConfig>,
    pub video: VideoEncoderInfo,
    /// Retry VERSION once after PAUSE on a persistent USB session.
    pub resume_usb: bool,
    /// Require a valid MD5 v2 challenge response from the mobile device.
    /// Set to `false` for aftermarket conversion boxes that echo the challenge.
    pub strict_auth: bool,
    pub timeout: Duration,
    /// Optional per-round handshake observer used by `probe::DialectSelection`.
    pub probe: Option<Arc<probe::ProbeProgress>>,
    /// Query `HU_DATA_SUBSCRIBE([0])` after `MATCH_STATUS` and before `HU_INFO` /
    /// `HU_STATISTIC_INFO` (as observed in the Honda `20772104` startup trace).
    pub query_data_subscribe_before_info: bool,
    /// Optional decrypted bidirectional timeline sink.
    pub trace: Option<mpsc::UnboundedSender<TraceEntry>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: (4, 2),
            dialect: HandshakeDialect::Standard,
            device: DeviceInfo {
                os: "Android".into(),
                brand: "baidu".into(),
                model: "OpenLife".into(),
                release: "11".into(),
                sdk_int: 30,
                bt_address: String::new(),
            },
            statistics: StatisticInfo {
                cuid: "12345678",
                version_name: "4.0.0",
                version_code: 16,
                channel: "20029999",
                ..Default::default()
            },
            features: Vec::new(),
            bt_features: None,
            video: VideoEncoderInfo {
                width: 1280,
                height: 720,
                frame_rate: 30,
            },
            resume_usb: false,
            strict_auth: true,
            timeout: Duration::from_secs(10),
            probe: None,
            query_data_subscribe_before_info: false,
            trace: None,
        }
    }
}

impl Config {
    /// Raw Honda Civic `20772104` startup sample (`docs/headswap-honda-20772104.md` §7):
    /// protocol `2.0`, `HU_DATA_SUBSCRIBE([0])` before `HU_INFO`/`HU_STATISTIC_INFO`,
    /// empty manufacturer/model, `version_name = "1.1.0"`, and `1024x768@30fps`.
    pub fn honda_20772104_sample() -> Self {
        Self {
            version: (2, 0),
            dialect: HandshakeDialect::Standard,
            device: DeviceInfo::default(),
            statistics: StatisticInfo {
                cuid: "12345678",
                version_name: "1.1.0",
                version_code: 16,
                channel: "20772104",
                ..Default::default()
            },
            video: VideoEncoderInfo {
                width: 1024,
                height: 768,
                frame_rate: 30,
            },
            query_data_subscribe_before_info: true,
            ..Default::default()
        }
    }

    /// Populate recommended USB AOA feature negotiation keys (`USB_MTU`, `CONNECT_TYPE`,
    /// `I_FRAME_INTERVAL`, `MULTI_TOUCH`, `CONTENT_ENCRYPTION`) if not already present.
    pub fn with_aoa_features(mut self) -> Self {
        let encrypted = i32::from(self.dialect == HandshakeDialect::CarWithEncrypted41);
        for (key, value) in [
            ("MULTI_TOUCH", 1),
            ("CONTENT_ENCRYPTION", encrypted),
            ("I_FRAME_INTERVAL", 300),
            ("USB_MTU", 16384),
            ("CONNECT_TYPE", 2),
        ] {
            if !self.features.iter().any(|(k, _)| k == key) {
                self.features.push((key.into(), value));
            }
        }
        self
    }
}

#[derive(Debug)]
pub enum Command {
    Input(InputEvent),
    Pause,
    Resume,
    /// Send vehicle telemetry (speed, GPS, oil, etc.) on CarLife Channel 7 (`VEHICLE`).
    Vehicle(VehicleData),
    /// Send gear telemetry (`HU_CAR_DATA_GEAR`) on CarLife Channel 7 (`VEHICLE`).
    Gear(i32),
    /// Send a raw CarLife service frame on the channel implied by `service_type`.
    Raw {
        service_type: u32,
        body: Vec<u8>,
    },
    /// Send one complete plaintext inner frame on its actual channel, preserving
    /// the timestamp. The session validates and encrypts it as negotiated.
    RawFrame(Chunk),
}

#[derive(Debug)]
pub enum Event {
    Ready {
        mobile: proto::MobileIdentity,
        video: VideoEncoderInfo,
    },
    Video {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    /// Native MEDIA, TTS and VR messages including format and playback controls.
    /// Independent audio lanes can deliver frames before the handshake.
    Audio(Message),
    /// Other runtime messages. Audio-lane messages outside [`Event::Audio`]
    /// (e.g. interrupts and feed ends), microphone commands, module status and
    /// media metadata can arrive before [`Event::Ready`].
    Control(Message),
}

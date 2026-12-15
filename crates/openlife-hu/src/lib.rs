//! Plaintext CarLife head unit. The caller owns rendering and audio playback.
pub mod probe;
mod session;
pub use session::run;
#[cfg(feature = "usb")]
pub mod usb;

use openlife_proto::{proto, DeviceInfo, InputEvent, Message, StatisticInfo, VideoEncoderInfo};
use std::{borrow::Cow, sync::Arc, time::Duration};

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

#[derive(Debug, Clone)]
pub struct Config {
    pub version: (i32, i32),
    pub dialect: HandshakeDialect,
    pub device: DeviceInfo,
    pub statistics: StatisticInfo<'static>,
    pub features: Vec<(Cow<'static, str>, i32)>,
    pub video: VideoEncoderInfo,
    /// Retry VERSION once after PAUSE on a persistent USB session.
    pub resume_usb: bool,
    /// Require a valid MD5 v2 challenge response from the mobile device.
    /// Set to `false` for aftermarket conversion boxes that echo the challenge.
    pub strict_auth: bool,
    pub timeout: Duration,
    /// Optional per-round handshake observer used by `probe::DialectSelection`.
    pub probe: Option<Arc<probe::ProbeProgress>>,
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
            video: VideoEncoderInfo {
                width: 1280,
                height: 720,
                frame_rate: 30,
            },
            resume_usb: false,
            strict_auth: true,
            timeout: Duration::from_secs(10),
            probe: None,
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Input(InputEvent),
    Pause,
    Resume,
    /// Send a raw CarLife service frame on the channel implied by `service_type`.
    Raw {
        service_type: u32,
        body: Vec<u8>,
    },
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
    /// Unhandled runtime command or vehicle messages received after `Ready`.
    Control(Message),
}

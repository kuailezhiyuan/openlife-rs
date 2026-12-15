//! Plaintext CarLife head unit. The caller owns rendering and audio playback.
mod session;
pub use session::run;
#[cfg(feature = "usb")]
pub mod usb;

use openlife_proto::{proto, DeviceInfo, InputEvent, Message, StatisticInfo, VideoEncoderInfo};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Config<'a> {
    pub version: (i32, i32),
    pub device: DeviceInfo,
    pub statistics: StatisticInfo<'a>,
    pub features: &'a [(&'a str, i32)],
    pub video: VideoEncoderInfo,
    /// Retry VERSION once after PAUSE on a persistent USB session.
    pub resume_usb: bool,
    /// Require a valid MD5 v2 challenge response from the mobile device.
    /// Set to `false` for aftermarket conversion boxes that echo the challenge.
    pub strict_auth: bool,
    pub timeout: Duration,
}

impl Default for Config<'_> {
    fn default() -> Self {
        Self {
            version: (4, 2),
            device: DeviceInfo {
                model: "OpenLife".into(),
                ..Default::default()
            },
            statistics: StatisticInfo {
                channel: "20000002",
                ..Default::default()
            },
            features: &[],
            video: VideoEncoderInfo {
                width: 1280,
                height: 720,
                frame_rate: 30,
            },
            resume_usb: false,
            strict_auth: true,
            timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Input(InputEvent),
    Pause,
    Resume,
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
}

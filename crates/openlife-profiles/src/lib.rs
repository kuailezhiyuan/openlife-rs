//! Head-unit profiles selected by the channel in HU_STATISTIC_INFO.
mod behavior;
pub mod honda;

pub use behavior::ProfileBehavior;
use openlife_md::machine::Size;
pub use openlife_md::{AssistantMode, CallMode, VideoQueueLimits, VideoRecovery};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoProfile {
    pub fixed_size: Option<Size>,
    pub pause_keepalive: Option<Duration>,
    pub recover_on_foreground: bool,
    pub max_frame_bytes: Option<usize>,
    pub queue: Option<VideoQueueLimits>,
    pub recovery: Option<VideoRecovery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    /// The channel this profile targets. Generic profiles have no channel.
    pub channel: Option<&'static str>,
    pub video: VideoProfile,
    pub media_max_age: Option<Duration>,
    pub duplicate_down_window: Option<Duration>,
    pub hud: Option<Hud>,
    pub siri_half_duplex: bool,
    pub assistant_mode: AssistantMode,
    /// Used only when the host requests automatic call routing.
    pub call_mode: CallMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hud {
    pub update_interval: Duration,
    pub keepalive_interval: Duration,
}

impl Profile {
    pub const fn generic() -> Self {
        Self {
            channel: None,
            media_max_age: None,
            duplicate_down_window: None,
            hud: None,
            siri_half_duplex: false,
            assistant_mode: AssistantMode::VrHalfDuplex,
            call_mode: CallMode::DownlinkOnly,
            video: VideoProfile {
                fixed_size: None,
                pause_keepalive: None,
                recover_on_foreground: false,
                max_frame_bytes: None,
                queue: None,
                recovery: None,
            },
        }
    }
}

pub fn resolve(channel: Option<&str>) -> Profile {
    match channel {
        Some(honda::CHANNEL_20772104) => honda::hu_20772104(),
        _ => Profile::generic(),
    }
}

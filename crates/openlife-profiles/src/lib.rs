//! Head-unit profiles selected by the channel in HU_STATISTIC_INFO.
mod behavior;
pub mod honda;

pub use behavior::ProfileBehavior;
pub use openlife_md::VideoRecovery;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoProfile {
    pub max_frame_bytes: Option<usize>,
    pub recovery: Option<VideoRecovery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    /// The channel this profile targets. Generic profiles have no channel.
    pub channel: Option<&'static str>,
    pub video: VideoProfile,
    pub duplicate_down_window: Option<Duration>,
    pub hud: Option<Hud>,
    pub siri_half_duplex: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hud {
    pub update_interval: Duration,
    pub rearm_after: Duration,
    pub resubscribe_timeout: Duration,
}

impl Profile {
    pub const fn generic() -> Self {
        Self {
            channel: None,
            duplicate_down_window: None,
            hud: None,
            siri_half_duplex: false,
            video: VideoProfile {
                max_frame_bytes: None,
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

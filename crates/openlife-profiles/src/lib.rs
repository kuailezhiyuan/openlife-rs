//! Head-unit profiles selected by the channel in HU_STATISTIC_INFO.
mod behavior;
pub mod honda;

pub use behavior::ProfileBehavior;
use openlife_md::machine::Size;
pub use openlife_md::{AssistantMode, AudioProfile, CallMode, VideoQueueLimits, VideoRecovery};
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
    pub audio: AudioProfile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hud {
    pub update_interval: Duration,
}

impl Profile {
    pub const fn generic() -> Self {
        Self {
            channel: None,
            media_max_age: None,
            duplicate_down_window: None,
            hud: None,
            audio: AudioProfile {
                assistant: AssistantMode::TtsHalfDuplex,
                call: CallMode::DownlinkOnly,
            },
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

/// Format a diagnostic summary of the resolved profile and which layer last changed each field.
///
/// This compares static layer values (`generic` -> `brand` -> `headunit`) against `effective`,
/// so an override that sets the same value as its base reports the underlying layer.
pub fn explain_profile(reported_channel: Option<&str>, effective: &Profile) -> String {
    let generic = Profile::generic();
    let (brand, headunit, matched) = match reported_channel {
        Some(honda::CHANNEL_20772104) => (honda::base(), honda::hu_20772104(), "honda/20772104"),
        _ => (generic, generic, "generic"),
    };

    fn src<T: PartialEq>(g: &T, b: &T, h: &T, e: &T) -> &'static str {
        if e != h {
            "override"
        } else if h != b {
            "headunit"
        } else if b != g {
            "brand"
        } else {
            "generic"
        }
    }

    format!(
        "reported_channel={} matched_profile={} \
         video.fixed_size={:?}({}) video.pause_keepalive={:?}({}) \
         video.recover_on_foreground={}({}) video.max_frame_bytes={:?}({}) \
         video.queue={:?}({}) video.recovery={:?}({}) \
         media_max_age={:?}({}) duplicate_down_window={:?}({}) \
         hud={:?}({}) audio.assistant={:?}({}) audio.call={:?}({})",
        reported_channel.unwrap_or("<none>"),
        matched,
        effective.video.fixed_size,
        src(
            &generic.video.fixed_size,
            &brand.video.fixed_size,
            &headunit.video.fixed_size,
            &effective.video.fixed_size
        ),
        effective.video.pause_keepalive,
        src(
            &generic.video.pause_keepalive,
            &brand.video.pause_keepalive,
            &headunit.video.pause_keepalive,
            &effective.video.pause_keepalive
        ),
        effective.video.recover_on_foreground,
        src(
            &generic.video.recover_on_foreground,
            &brand.video.recover_on_foreground,
            &headunit.video.recover_on_foreground,
            &effective.video.recover_on_foreground
        ),
        effective.video.max_frame_bytes,
        src(
            &generic.video.max_frame_bytes,
            &brand.video.max_frame_bytes,
            &headunit.video.max_frame_bytes,
            &effective.video.max_frame_bytes
        ),
        effective.video.queue,
        src(
            &generic.video.queue,
            &brand.video.queue,
            &headunit.video.queue,
            &effective.video.queue
        ),
        effective.video.recovery,
        src(
            &generic.video.recovery,
            &brand.video.recovery,
            &headunit.video.recovery,
            &effective.video.recovery
        ),
        effective.media_max_age,
        src(
            &generic.media_max_age,
            &brand.media_max_age,
            &headunit.media_max_age,
            &effective.media_max_age
        ),
        effective.duplicate_down_window,
        src(
            &generic.duplicate_down_window,
            &brand.duplicate_down_window,
            &headunit.duplicate_down_window,
            &effective.duplicate_down_window
        ),
        effective.hud,
        src(&generic.hud, &brand.hud, &headunit.hud, &effective.hud),
        effective.audio.assistant,
        src(
            &generic.audio.assistant,
            &brand.audio.assistant,
            &headunit.audio.assistant,
            &effective.audio.assistant
        ),
        effective.audio.call,
        src(
            &generic.audio.call,
            &brand.audio.call,
            &headunit.audio.call,
            &effective.audio.call
        ),
    )
}

/// Format a diagnostic summary of the static 3-layer resolution for `channel`.
pub fn explain(channel: Option<&str>) -> String {
    explain_profile(channel, &resolve(channel))
}

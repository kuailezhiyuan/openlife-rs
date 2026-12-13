use openlife_md::PolicyPatch;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

/// Stable identifier for a saved manual selection.
pub type ProfileId = String;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Exact(String),
    Prefix(String),
}

/// Static settings only. Each connection owns its own navigation state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationConfig {
    /// Rearm a running module for a new route unless an unused rise is reusable.
    pub retrigger_on_new_route: bool,
    /// Maximum wait for a fresh START while an old subscription remains active.
    pub stale_subscription_timeout_ms: u64,
}

/// Sharing a single NAVI module between HUD routes and Ch4 prompts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NaviModuleConfig {
    /// Time to retain the prompt's claim after TTS_END has been written.
    pub tts_hangover_ms: u64,
    /// Reuse an unconsumed rise strictly younger than this. Zero disables reuse.
    pub fresh_rearm_window_ms: u64,
}

/// Timing for optional, source-driven keyframe recovery. Both intervals must
/// be positive so a retry cannot continually reschedule itself at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct VideoRecoveryConfig {
    /// Age of the latest admitted phone IDR before checking for an idle queue.
    pub refresh_after_ms: NonZeroU64,
    /// Minimum interval between attempts across all request reasons.
    pub min_request_interval_ms: NonZeroU64,
}

impl VideoRecoveryConfig {
    /// Returns None if either interval is zero.
    pub fn new(refresh_after_ms: u64, min_request_interval_ms: u64) -> Option<Self> {
        Some(Self {
            refresh_after_ms: NonZeroU64::new(refresh_after_ms)?,
            min_request_interval_ms: NonZeroU64::new(min_request_interval_ms)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Profile {
    pub id: ProfileId,
    pub name: String,
    /// A profile with no channel rules is available for manual selection only.
    #[serde(default)]
    pub rules: Vec<Rule>,
    pub policy: PolicyPatch,
    /// None leaves navigation entirely under host control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navigation: Option<NavigationConfig>,
    /// None keeps Ch4 independent of the navigation module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub navi_module: Option<NaviModuleConfig>,
    /// The host must explicitly install a scheduler to use these timings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_recovery: Option<VideoRecoveryConfig>,
}

impl Profile {
    /// A manual-only profile with no overrides.
    pub fn new(id: impl Into<ProfileId>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            rules: Vec::new(),
            policy: PolicyPatch::new(),
            navigation: None,
            navi_module: None,
            video_recovery: None,
        }
    }

    pub fn with_rules(mut self, rules: Vec<Rule>) -> Self {
        self.rules = rules;
        self
    }

    pub fn with_policy(mut self, policy: PolicyPatch) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_video_recovery(mut self, config: VideoRecoveryConfig) -> Self {
        self.video_recovery = Some(config);
        self
    }

    pub fn with_navi_module(mut self, config: NaviModuleConfig) -> Self {
        self.navi_module = Some(config);
        self
    }

    pub fn with_navigation(mut self, config: NavigationConfig) -> Self {
        self.navigation = Some(config);
        self
    }
}

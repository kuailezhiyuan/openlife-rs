use crate::{NaviModuleConfig, NavigationConfig, Profile, Rule, VideoRecoveryConfig};
use openlife_md::{Override, PolicyPatch};

// Channel and regression references are in SOURCES.md.
pub(super) fn profile() -> Profile {
    Profile::new("honda-20772104", "Honda Civic (20772104)")
        .with_rules(vec![Rule::Exact("20772104".into())])
        .with_policy(
            PolicyPatch::new()
                // Profile choice. Empty field 5 follows cp2cl f73ed161.
                .with_max_artwork_bytes(0)
                // Carlife_on_box d9397d90, NativeServiceState.media / utf8Limit.
                .with_max_title_bytes(Override::Set(255))
                .with_max_artist_bytes(Override::Set(255)),
        )
        // HeadSwap c87907e6 reports lost arrows on Breeze 20832120.
        // Wait for a fresh TBT START only while an old subscription is active.
        .with_navigation(NavigationConfig {
            retrigger_on_new_route: true,
            stale_subscription_timeout_ms: 1_500,
        })
        // HeadSwap c531d545 AaBridge.rearmNavi (h137), plus the P2L tail.
        .with_navi_module(NaviModuleConfig {
            tts_hangover_ms: 300,
            fresh_rearm_window_ms: 5_000,
        })
        // HeadSwap c531d545 ADR 0005 (refresh) and Carlife_on_box d9397d90
        // VideoQueueTest (retry). See SOURCES.md for the different mechanisms.
        .with_video_recovery(VideoRecoveryConfig::new(2_000, 1_500).expect("positive intervals"))
}

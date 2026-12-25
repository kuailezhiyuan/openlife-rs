use openlife_md::{
    AssistantMode, AudioProfile, CallMode, HandshakeEvent, HostNavigation, KeyframeReason, RouteId,
    SessionBehavior, SessionEvent::*, StandardBehavior, Subscriptions,
};
use openlife_profiles::{explain, honda, resolve, Profile, ProfileBehavior};
use std::time::{Duration, Instant};

#[test]
fn only_the_exact_channel_selects_the_honda_unit() {
    assert_eq!(honda::base(), Profile::generic());
    assert_eq!(Profile::generic().channel, None);
    assert_eq!(Profile::generic().media_max_age, None);
    assert_eq!(honda::hu_20772104().channel, Some("20772104"));
    assert_eq!(
        honda::hu_20772104().media_max_age,
        Some(Duration::from_millis(300))
    );
    assert_eq!(resolve(Some("20772104")), honda::hu_20772104());
    for channel in [None, Some(""), Some("20772105"), Some("20772104 ")] {
        assert_eq!(resolve(channel), Profile::generic());
    }
}

#[test]
fn music_expiry_follows_channel_changes_and_resets_on_reconnect() {
    let mut behavior = ProfileBehavior::new(Default::default());
    let limit = Some(Duration::from_millis(300));
    for (channel, age) in [("20772104", limit), ("20772105", None), ("20772104", limit)] {
        behavior.on_event(Instant::now(), ChannelId(Some(channel.into())));
        assert_eq!(behavior.media_max_age(), age);
    }
    let reconnected = ProfileBehavior::new(Default::default());
    assert_eq!(reconnected.media_max_age(), None);
}

#[test]
fn channel_updates_preserve_standard_actions_and_throttling() {
    let mut behavior = ProfileBehavior::new(Subscriptions {
        navigation: true,
        media: true,
    });
    let mut standard = StandardBehavior::default();
    let now = Instant::now();
    let demand = VideoKeyframeDemand(KeyframeReason::QueueDrop);
    assert_eq!(behavior.profile(), Profile::generic());
    for event in [VideoStream(true), demand.clone(), TbtSubscription(true)] {
        assert_eq!(
            behavior.on_event(now, event.clone()),
            standard.on_event(now, event)
        );
    }

    for channel in [Some("20772104"), Some("20772104"), None, Some("20062100")] {
        for event in [
            ChannelId(channel.map(str::to_owned)),
            Host(HostNavigation::TurnHidden(RouteId(1))),
            demand.clone(),
        ] {
            assert_eq!(
                behavior.on_event(now, event.clone()),
                standard.on_event(now, event)
            );
        }
        assert_eq!(behavior.profile(), resolve(channel));
        let honda = channel == Some("20772104");
        assert_eq!(
            behavior.audio_profile(),
            AudioProfile {
                assistant: if honda {
                    AssistantMode::VrHalfDuplex
                } else {
                    AssistantMode::TtsHalfDuplex
                },
                call: CallMode::DownlinkOnly,
            }
        );
        assert_eq!(behavior.tts_requires_navi(), honda);
        if !honda {
            for event in [TtsStarting, TtsEnded] {
                assert_eq!(
                    behavior.on_event(now, event.clone()),
                    standard.on_event(now, event)
                );
            }
        }
        assert!(behavior.subscriptions().navigation);
        assert!(behavior.subscriptions().media);
        let stats = HandshakeEvent::Statistics { online: true };
        assert_eq!(behavior.handshake(stats), standard.handshake(stats));
    }
    let later = now + Duration::from_secs(2);
    assert_eq!(
        behavior.on_event(later, demand.clone()),
        standard.on_event(later, demand)
    );
}

#[test]
fn video_config_overrides_persist_across_channels_without_changing_identity() {
    let mut behavior = ProfileBehavior::new(Default::default())
        .with_bluetooth_music()
        .with_video_config(|video| {
            video.recover_on_foreground = false;
        });

    assert!(!behavior.video_profile().recover_on_foreground);
    assert!(behavior.carlife_music());
    assert!(behavior
        .explain()
        .contains("reported_channel=<none> matched_profile=generic"));

    // Explicit override survives repeated Honda channel identification while
    // leaving channel identity, Honda audio/HUD rules, and BT music protection intact.
    for _ in 0..2 {
        behavior.on_event(Instant::now(), ChannelId(Some("20772104".into())));
        assert_eq!(behavior.profile().channel, Some("20772104"));
        assert!(!behavior.video_profile().recover_on_foreground);
        assert!(!behavior.carlife_music());
        assert!(behavior.tts_requires_navi());
        let summary = behavior.explain();
        assert!(summary.contains("reported_channel=20772104 matched_profile=honda/20772104"));
        assert!(summary.contains("video.recover_on_foreground=false(override)"));
        assert!(summary.contains("video.pause_keepalive=Some(2s)(headunit)"));
        assert!(summary.contains("video.max_frame_bytes=Some(580000)(headunit)"));
        assert!(summary.contains("duplicate_down_window=Some(150ms)(headunit)"));
    }

    // Switching to an unknown channel reverts other fields to generic while
    // preserving the raw reported channel in diagnostics.
    behavior.on_event(Instant::now(), ChannelId(Some("20772105".into())));
    assert_eq!(behavior.profile().channel, None);
    assert!(behavior.carlife_music());
    assert_eq!(behavior.media_max_age(), None);
    let summary = behavior.explain();
    assert!(summary.contains("reported_channel=20772105 matched_profile=generic"));
    assert!(summary.contains("video.recover_on_foreground=false(generic)"));

    let static_honda = explain(Some("20772104"));
    assert!(static_honda.contains("video.recover_on_foreground=true(headunit)"));
    assert!(static_honda.contains("video.queue=Some("));
    assert!(static_honda.contains("video.recovery=Some("));
}

#[test]
fn explain_reflects_audio_config_overrides() {
    let mut behavior = ProfileBehavior::new(Default::default()).with_audio_config(|audio| {
        audio.assistant = AssistantMode::TtsHalfDuplex;
        audio.call = CallMode::VrDuplex;
    });

    behavior.on_event(Instant::now(), ChannelId(Some("20772104".into())));
    let honda_summary = behavior.explain();
    assert!(honda_summary.contains("audio.assistant=TtsHalfDuplex(override)"));
    assert!(honda_summary.contains("audio.call=VrDuplex(override)"));

    behavior.on_event(Instant::now(), ChannelId(Some("20772105".into())));
    let generic_summary = behavior.explain();
    assert!(generic_summary.contains("audio.assistant=TtsHalfDuplex(generic)"));
    assert!(generic_summary.contains("audio.call=VrDuplex(override)"));
}

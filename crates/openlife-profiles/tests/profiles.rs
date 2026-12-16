use openlife_md::{
    AssistantMode, AudioProfile, CallMode, HandshakeEvent, HostNavigation, KeyframeReason, RouteId,
    SessionBehavior, SessionEvent::*, StandardBehavior, Subscriptions,
};
use openlife_profiles::{honda, resolve, Profile, ProfileBehavior};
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
                assistant: AssistantMode::VrHalfDuplex,
                call: CallMode::DownlinkOnly,
                close_mic_before_direct_reply: honda,
                restart_vr_before_listen: honda,
                idle_before_vr_stop: honda,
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

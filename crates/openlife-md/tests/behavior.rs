use openlife_md::{
    HostNavigation::TurnChanged, KeyframeReason, NextTurn, RouteId, SessionAction, SessionBehavior,
    SessionEvent, StandardBehavior, Track, TurnDetail,
};
use std::time::{Duration, Instant};

#[test]
fn standard_sessions_offer_no_subscriptions_or_deadlines_and_keep_media_intact() {
    let mut behavior = StandardBehavior::default();
    let offers = behavior.subscriptions();
    assert!(!offers.navigation && !offers.media);
    assert_eq!(behavior.next_deadline(), None);
    let original = Track {
        song: Some("ab路z".into()),
        artist: Some("🎵🎵".into()),
        album: Some("Album".into()),
        ..Track::default()
    };
    let mut track = original.clone();
    let mut art = Some(vec![1, 2, 3]);
    behavior.filter_media(&mut track, &mut art);
    assert_eq!(track, original);
    assert_eq!(art, Some(vec![1, 2, 3]));
}

#[test]
fn prompts_start_immediately_and_end_without_a_second_init() {
    let mut behavior = StandardBehavior::default();
    let now = Instant::now();
    for _ in 0..2 {
        assert!(matches!(
            behavior.on_event(now, SessionEvent::TtsStarting).as_slice(),
            [SessionAction::EmitTtsInit]
        ));
        assert!(behavior.on_event(now, SessionEvent::TtsEnded).is_empty());
    }
}

#[test]
fn keyframe_demands_share_a_two_second_budget_from_the_first_open_stream_request() {
    use KeyframeReason::{EncoderStart, QueueDrop, TransportBackpressure};
    use SessionEvent::{VideoKeyframeDemand, VideoStream};
    let mut behavior = StandardBehavior::default();
    let now = Instant::now();
    assert!(behavior
        .on_event(now, VideoKeyframeDemand(EncoderStart))
        .is_empty());
    assert!(behavior.on_event(now, VideoStream(true)).is_empty());
    assert!(matches!(
        behavior
            .on_event(now, VideoKeyframeDemand(EncoderStart))
            .as_slice(),
        [SessionAction::RequestKeyframe]
    ));
    assert!(behavior
        .on_event(
            now + Duration::from_millis(1999),
            VideoKeyframeDemand(QueueDrop)
        )
        .is_empty());
    assert!(matches!(
        behavior
            .on_event(
                now + Duration::from_secs(2),
                VideoKeyframeDemand(TransportBackpressure)
            )
            .as_slice(),
        [SessionAction::RequestKeyframe]
    ));
    assert!(behavior
        .on_event(now + Duration::from_secs(3), VideoStream(false))
        .is_empty());
    assert!(behavior
        .on_event(now + Duration::from_secs(4), VideoKeyframeDemand(QueueDrop))
        .is_empty());
    assert_eq!(behavior.next_deadline(), None);
}

#[test]
fn turn_forwarding_follows_the_current_tbt_subscription() {
    let mut behavior = StandardBehavior::default();
    let now = Instant::now();
    let turn = NextTurn {
        action: 1,
        next_turn: 7,
        road_name: "Lake Road".into(),
        total_distance: 500,
        remaining_distance: 100,
        detail: TurnDetail::TimeSeconds(12),
    };
    let change = || SessionEvent::Host(TurnChanged(RouteId(1), turn.clone()));
    assert!(behavior.on_event(now, SessionEvent::Ready).is_empty());
    assert!(behavior.on_event(now, change()).is_empty());
    for active in [true, true, false, false, true] {
        assert!(behavior
            .on_event(now, SessionEvent::TbtSubscription(active))
            .is_empty());
        let actions = behavior.on_event(now, change());
        if active {
            assert!(
                matches!(actions.as_slice(), [SessionAction::SendNextTurn(value)] if value == &turn)
            );
        } else {
            assert!(actions.is_empty());
        }
    }
}

#[test]
fn route_lifecycle_controls_the_module_and_hide_requires_a_subscription() {
    use openlife_md::{HostNavigation::*, NavigationStatus::*, SessionAction::*, SessionEvent::*};
    let mut behavior = StandardBehavior::default();
    let now = Instant::now();
    let route = RouteId(11);
    assert_eq!(
        behavior.on_event(now, Host(RouteStarted(route))),
        [SetNaviModule(Running)]
    );
    assert!(behavior.on_event(now, Host(TurnHidden(route))).is_empty());
    assert!(behavior.on_event(now, TbtSubscription(true)).is_empty());
    assert_eq!(
        behavior.on_event(now, Host(TurnHidden(route))),
        [SendNextTurn(NextTurn {
            action: 3,
            next_turn: 0x18,
            road_name: String::new(),
            total_distance: 0,
            remaining_distance: 0,
            detail: TurnDetail::TimeSeconds(0),
        })]
    );
    assert_eq!(
        behavior.on_event(now, Host(RouteEnded(route))),
        [SetNaviModule(Idle)]
    );
    assert_eq!(
        behavior.on_event(now, Host(SourceChanged)),
        [SetNaviModule(Idle)]
    );
}

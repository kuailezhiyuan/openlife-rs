use openlife_md::{
    HostNavigation::*,
    NavigationStatus::*,
    NextTurn, RouteId,
    SessionAction::*,
    SessionBehavior,
    SessionEvent::{self, *},
    Subscriptions, TurnDetail,
};
use openlife_profiles::ProfileBehavior;
use std::time::{Duration, Instant};

const ROUTE: RouteId = RouteId(1);
const TICK: SessionEvent = Tick {
    video_queue_empty: true,
};

fn subscribed(now: Instant) -> ProfileBehavior {
    let mut behavior = ProfileBehavior::new(Subscriptions {
        navigation: true,
        media: false,
    });
    behavior.on_event(now, TbtSubscription(true));
    behavior.on_event(now, ChannelId(Some("20772104".into())));
    behavior
}

fn turn(action: i32, distance: i32, name: &str) -> NextTurn {
    NextTurn {
        action,
        next_turn: 7,
        road_name: name.into(),
        total_distance: 500,
        remaining_distance: distance,
        detail: TurnDetail::TimeSeconds(45),
    }
}

fn change(distance: i32) -> SessionEvent {
    Host(TurnChanged(ROUTE, turn(2, distance, "人民路")))
}

#[test]
fn fit_cluster_text_only_for_honda_show_and_update() {
    let now = Instant::now();
    let mut b = subscribed(now);
    for (source, expected) in [
        ("人民路", "人民路"),
        ("R1", "R1    "),
        ("A123456789012345", "A1234567890123                "),
        ("一二三四五六七八九十百", "一二三四五六七八九十"),
        ("一二三四五六七八九十A路", "一二三四五六七八九十A"),
        ("  G\u{ad}4\t  京港澳\n高速\0", "G4 京港澳 高速 "),
        ("😀😀😀😀😀😀😀😀", "😀😀😀😀😀😀😀"),
        ("абвгдежзийклм", "абвгдежзийкл  "),
        (" \n\u{200b}", "左转"),
    ] {
        let event = Host(TurnChanged(ROUTE, turn(1, 100, source)));
        assert_eq!(
            b.on_event(now, event),
            [SendNextTurn(turn(1, 100, expected))]
        );
    }
    let hide = turn(3, 0, "");
    assert_eq!(
        b.on_event(now, Host(TurnChanged(ROUTE, hide.clone()))),
        [SendNextTurn(hide)]
    );
    b.on_event(now, ChannelId(None));
    for name in ["", "R1", "一二三四五六七八九十百"] {
        let plain = turn(2, 50, name);
        assert_eq!(
            b.on_event(now, Host(TurnChanged(ROUTE, plain.clone()))),
            [SendNextTurn(plain)]
        );
    }
    assert_eq!(b.next_deadline(), None);
}

#[test]
fn combine_latest_distance_with_video_tick_and_never_delay_a_new_turn() {
    let now = Instant::now();
    let mut b = subscribed(now);
    b.on_event(now, VideoStream(true));
    b.on_event(now, VideoIdrSent);
    let start = now + Duration::from_secs(1);
    assert_eq!(
        b.on_event(start, change(100)),
        [SendNextTurn(turn(1, 100, "人民路"))]
    );
    for distance in [97, 80, 75] {
        assert!(b
            .on_event(start + Duration::from_millis(450), change(distance))
            .is_empty());
    }
    let due = start + Duration::from_secs(1);
    assert_eq!(b.next_deadline(), Some(due));
    assert!(b.on_event(due - Duration::from_millis(1), TICK).is_empty());
    assert_eq!(
        b.on_event(due, TICK),
        [RequestKeyframe, SendNextTurn(turn(2, 75, "人民路"))]
    );
    assert!(b.on_event(due, change(61)).is_empty());
    assert_eq!(
        b.on_event(due, Host(TurnChanged(ROUTE, turn(2, 200, "新街")))),
        [SendNextTurn(turn(1, 200, "新街"))]
    );
    assert!(b.on_event(due + Duration::from_secs(1), TICK).is_empty());
}

#[test]
fn idle_rearm_waits_for_start_or_timeout_and_uses_latest_turn() {
    let now = Instant::now();
    for restart in [true, false] {
        let mut b = subscribed(now);
        b.on_event(now, Host(RouteStarted(ROUTE)));
        b.on_event(now, change(400));
        let idle = now + Duration::from_secs(10);
        assert_eq!(
            b.on_event(idle, change(300)),
            [SetNaviModule(Idle), SetNaviModule(Running)]
        );
        let due = idle + Duration::from_millis(1500);
        assert!(b
            .on_event(idle, ChannelId(Some("20772104".into())))
            .is_empty());
        assert!(b
            .on_event(due - Duration::from_millis(1), change(280))
            .is_empty());
        assert_eq!(b.next_deadline(), Some(due));
        let actions = if restart {
            b.on_event(due - Duration::from_millis(1), TbtSubscription(true))
        } else {
            b.on_event(due, TICK)
        };
        assert_eq!(actions, [SendNextTurn(turn(1, 280, "人民路"))]);
        assert_eq!(b.next_deadline(), None);
        assert!(b.on_event(due, TICK).is_empty());
    }
}

#[test]
fn cancellation_and_source_changes_cannot_replay_stale_turns() {
    let start = Instant::now();
    for cancel in [
        Host(TurnHidden(ROUTE)),
        Host(RouteEnded(ROUTE)),
        Host(RouteStarted(RouteId(2))),
        Host(SourceChanged),
        ChannelId(None),
    ] {
        let mut b = subscribed(start);
        b.on_event(start, change(400));
        let now = start + Duration::from_secs(11);
        b.on_event(now, change(310));
        b.on_event(now, TbtSubscription(false));
        assert_eq!(b.next_deadline(), None);
        assert!(b.on_event(now, change(250)).is_empty());
        assert!(b.on_event(now + Duration::from_secs(2), TICK).is_empty());
        b.on_event(now + Duration::from_secs(2), cancel);
        assert!(b
            .on_event(now + Duration::from_secs(2), TbtSubscription(true))
            .is_empty());
    }
}

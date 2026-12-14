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

fn ready(now: Instant) -> ProfileBehavior {
    let mut b = subscribed(now);
    assert_eq!(
        b.on_event(now, Host(RouteStarted(ROUTE))),
        [SetNaviModule(Running)]
    );
    assert!(b.on_event(now, TbtSubscription(true)).is_empty());
    b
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

fn end_turn() -> openlife_md::SessionAction {
    SendNextTurn(NextTurn {
        action: 3,
        next_turn: 24,
        road_name: "目的地".into(),
        total_distance: 0,
        remaining_distance: 0,
        detail: TurnDetail::TimeSeconds(0),
    })
}

#[test]
fn route_end_cancels_pending_reshow_and_cannot_replay_after_resubscription() {
    let now = Instant::now();
    for end in [Host(RouteEnded(ROUTE)), Host(SourceChanged)] {
        let mut b = ready(now);
        b.on_event(now, change(400));
        let idle = now + Duration::from_secs(10);
        b.on_event(idle, change(200));
        let due = b.next_deadline().unwrap();
        assert_eq!(b.on_event(idle, TtsStarting), [EmitTtsInit]);
        assert_eq!(b.on_event(idle, end), [end_turn()]);
        assert_eq!(b.next_deadline(), None);
        assert!(b.on_event(idle, Host(SourceChanged)).is_empty());
        assert!(b.on_event(due, TICK).is_empty());
        assert!(b.on_event(due, TbtSubscription(true)).is_empty());
        assert_eq!(b.on_event(due, TtsEnded), [SetNaviModule(Idle)]);
    }
}

#[test]
fn hidden_or_unsubscribed_turn_does_not_get_another_end() {
    let now = Instant::now();
    for event in [Host(TurnHidden(ROUTE)), TbtSubscription(false)] {
        let mut b = ready(now);
        b.on_event(now, change(100));
        b.on_event(now, event);
        assert_eq!(
            b.on_event(now, Host(RouteEnded(ROUTE))),
            [SetNaviModule(Idle)]
        );
    }
}

#[test]
fn fit_cluster_text_only_for_honda_show_and_update() {
    let now = Instant::now();
    let mut b = ready(now);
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
    let mut b = ready(now);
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
        let mut b = ready(now);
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
        let mut b = ready(start);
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

#[test]
fn late_honda_identification_keeps_the_running_route_until_its_last_owner_ends() {
    let now = Instant::now();
    for prompt in [false, true] {
        let mut b = ProfileBehavior::new(Subscriptions::default());
        assert_eq!(
            b.on_event(now, Host(RouteStarted(ROUTE))),
            [SetNaviModule(Running)]
        );
        if prompt {
            assert_eq!(b.on_event(now, TtsStarting), [EmitTtsInit]);
        }
        assert!(b
            .on_event(now, ChannelId(Some("20772104".into())))
            .is_empty());
        let mut actions = b.on_event(now, Host(RouteEnded(ROUTE)));
        if prompt {
            assert!(actions.is_empty());
            actions = b.on_event(now, TtsEnded);
        }
        assert_eq!(actions, [SetNaviModule(Idle)]);
    }
}

#[test]
fn late_honda_identification_adopts_a_prompt_without_restarting_it() {
    let now = Instant::now();
    let mut b = ProfileBehavior::new(Subscriptions::default());
    assert_eq!(b.on_event(now, TtsStarting), [EmitTtsInit]);
    let identify = ChannelId(Some("20772104".into()));
    assert_eq!(b.on_event(now, identify.clone()), [SetNaviModule(Running)]);
    assert!(b.on_event(now, identify).is_empty());
    assert!(b.on_event(now, Host(RouteStarted(ROUTE))).is_empty());
    assert!(b.on_event(now, TtsEnded).is_empty());
    assert_eq!(b.on_event(now, Host(SourceChanged)), [SetNaviModule(Idle)]);
}

#[test]
fn late_honda_identification_reuses_the_original_raise_and_subscription() {
    let now = Instant::now();
    for renewed in [true, false] {
        let mut b = ProfileBehavior::new(Subscriptions {
            navigation: true,
            media: false,
        });
        b.on_event(now, TbtSubscription(true));
        b.on_event(now, Host(RouteStarted(ROUTE)));
        if renewed {
            b.on_event(now, TbtSubscription(true));
        }
        let later = now + Duration::from_secs(1);
        assert!(b
            .on_event(later, ChannelId(Some("20772104".into())))
            .is_empty());
        let mut actions = b.on_event(later, change(200));
        if !renewed {
            assert!(actions.is_empty());
            let due = now + Duration::from_millis(1500);
            assert_eq!(b.next_deadline(), Some(due));
            actions = b.on_event(due, TICK);
        }
        assert_eq!(actions, [SendNextTurn(turn(1, 200, "人民路"))]);
    }
}

#[test]
fn late_honda_identification_does_not_reuse_a_raise_that_already_showed_a_turn() {
    let now = Instant::now();
    let mut b = ProfileBehavior::new(Subscriptions {
        navigation: true,
        media: false,
    });
    b.on_event(now, TbtSubscription(true));
    b.on_event(now, Host(RouteStarted(ROUTE)));
    let show = turn(1, 200, "人民路");
    assert_eq!(
        b.on_event(now, Host(TurnChanged(ROUTE, show.clone()))),
        [SendNextTurn(show)]
    );
    b.on_event(now, ChannelId(Some("20772104".into())));
    assert_eq!(
        b.on_event(now, change(180)),
        [SetNaviModule(Idle), SetNaviModule(Running)]
    );
}

#[test]
fn route_and_prompt_hold_navi_until_both_end() {
    let now = Instant::now();
    for route_first in [false, true] {
        for route_ends_first in [false, true] {
            let mut b = subscribed(now);
            let start = Host(RouteStarted(ROUTE));
            let end = Host(RouteEnded(ROUTE));
            if route_first {
                assert_eq!(b.on_event(now, start), [SetNaviModule(Running)]);
                assert_eq!(b.on_event(now, TtsStarting), [EmitTtsInit]);
            } else {
                assert_eq!(
                    b.on_event(now, TtsStarting),
                    [SetNaviModule(Running), EmitTtsInit]
                );
                assert!(b.on_event(now, start).is_empty());
            }
            let (first, last) = if route_ends_first {
                (end, TtsEnded)
            } else {
                (TtsEnded, end)
            };
            assert!(b.on_event(now, first).is_empty());
            assert_eq!(b.on_event(now, last), [SetNaviModule(Idle)]);
        }
    }
}

#[test]
fn old_subscription_waits_for_a_new_start_or_the_original_deadline() {
    let now = Instant::now();
    let due = now + Duration::from_millis(1500);
    for release in [TbtSubscription(true), TICK, change(310)] {
        let mut b = subscribed(now);
        assert_eq!(b.on_event(now, change(400)), [SetNaviModule(Running)]);
        assert!(b
            .on_event(due - Duration::from_millis(1), change(310))
            .is_empty());
        assert_eq!(b.next_deadline(), Some(due));
        let show = [SendNextTurn(turn(1, 310, "人民路"))];
        assert_eq!(b.on_event(due, release), show);
        assert_eq!(b.next_deadline(), None);
        assert_eq!(b.on_event(due, TbtSubscription(true)), show);
        assert!(b.on_event(due, TICK).is_empty());
    }
}

#[test]
fn no_subscription_never_sends_a_turn_even_after_timeout() {
    let now = Instant::now();
    let mut b = ProfileBehavior::new(Subscriptions {
        navigation: true,
        media: false,
    });
    b.on_event(now, ChannelId(Some("20772104".into())));
    assert_eq!(
        b.on_event(now, Host(RouteStarted(ROUTE))),
        [SetNaviModule(Running)]
    );
    assert!(b.on_event(now, change(100)).is_empty());
    let later = now + Duration::from_secs(12);
    assert_eq!(b.next_deadline(), None);
    assert!(b.on_event(later, TICK).is_empty());
    assert!(b.on_event(later, change(80)).is_empty());
    assert_eq!(
        b.on_event(later, TbtSubscription(true)),
        [SendNextTurn(turn(1, 80, "人民路"))]
    );
}

#[test]
fn only_an_unused_raise_younger_than_five_seconds_can_be_reused() {
    let now = Instant::now();
    for delay in [2500, 4999, 5000] {
        let mut b = subscribed(now);
        assert_eq!(
            b.on_event(now, TtsStarting),
            [SetNaviModule(Running), EmitTtsInit]
        );
        assert!(b.on_event(now, Host(RouteStarted(ROUTE))).is_empty());
        assert!(b
            .on_event(now + Duration::from_millis(700), TbtSubscription(true))
            .is_empty());
        let at = now + Duration::from_millis(delay);
        let output = b.on_event(at, change(200));
        let rearm = [SetNaviModule(Idle), SetNaviModule(Running)];
        let show = [SendNextTurn(turn(1, 200, "人民路"))];
        if delay == 5000 {
            assert_eq!(output, rearm);
            assert_eq!(b.on_event(at, TbtSubscription(true)), show);
        } else {
            assert_eq!(output, show);
        }
        assert_eq!(b.on_event(at, Host(RouteEnded(ROUTE))), [end_turn()]);
        assert!(b.on_event(at, Host(RouteStarted(ROUTE))).is_empty());
        assert_eq!(b.on_event(at, change(200)), rearm);
        assert_eq!(b.on_event(at, TbtSubscription(true)), show);
        assert!(b.on_event(at, TtsEnded).is_empty());
        assert_eq!(
            b.on_event(at, Host(SourceChanged)),
            [end_turn(), SetNaviModule(Idle)]
        );
    }
}

#[test]
fn moving_turns_reshow_every_ten_seconds_without_rearming() {
    let now = Instant::now();
    let mut b = ready(now);
    for second in 0..=25 {
        let at = now + Duration::from_secs(second);
        let distance = 400 - second as i32 * 10;
        let action = if second % 10 == 0 { 1 } else { 2 };
        assert_eq!(
            b.on_event(at, change(distance)),
            [SendNextTurn(turn(action, distance, "人民路"))]
        );
        assert_eq!(b.next_deadline(), None);
    }
    let at = now + Duration::from_millis(25100);
    assert_eq!(
        b.on_event(at, change(190)),
        [SendNextTurn(turn(1, 190, "人民路"))]
    );
}

#[test]
fn stationary_updates_need_new_input_for_the_five_second_keepalive() {
    let now = Instant::now();
    let mut b = ready(now);
    let at = |s| now + Duration::from_secs(s);
    assert_eq!(
        b.on_event(now, change(30)),
        [SendNextTurn(turn(1, 30, "人民路"))]
    );
    let update = [SendNextTurn(turn(2, 30, "人民路"))];
    assert_eq!(b.on_event(at(1), change(30)), update);
    assert!(b
        .on_event(at(1) + Duration::from_millis(100), change(30))
        .is_empty());
    assert!(b.on_event(at(2), TICK).is_empty());
    for second in 2..=5 {
        assert!(b.on_event(at(second), change(30)).is_empty());
        assert_eq!(b.next_deadline(), None);
    }
    assert!(b.on_event(at(6), TICK).is_empty());
    assert_eq!(b.on_event(at(6), change(30)), update);
    assert!(b.on_event(at(10), TICK).is_empty());
    assert_eq!(
        b.on_event(at(10), change(30)),
        [SendNextTurn(turn(1, 30, "人民路"))]
    );
}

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
fn route_end_cancels_pending_distance_and_cannot_replay_after_resubscription() {
    let now = Instant::now();
    for end in [Host(RouteEnded(ROUTE)), Host(SourceChanged)] {
        let mut b = ready(now);
        b.on_event(now, change(400));
        let idle = now + Duration::from_secs(10);
        b.on_event(idle, change(200));
        assert!(b.on_event(idle, change(190)).is_empty());
        let due = b.next_deadline().unwrap();
        assert_eq!(b.on_event(idle, TtsStarting), [EmitTtsInit]);
        assert_eq!(b.on_event(idle, end), [end_turn(), SetNaviModule(Idle)]);
        assert_eq!(b.next_deadline(), None);
        assert!(b.on_event(idle, Host(SourceChanged)).is_empty());
        assert!(b.on_event(due, TICK).is_empty());
        assert!(b.on_event(due, TbtSubscription(true)).is_empty());
        assert!(b.on_event(due, TtsEnded).is_empty());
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
    for (index, (source, expected)) in [
        ("人民路", "人民路"),
        ("R1", "R1    "),
        ("A123456789012345", "A1234567890123                "),
        ("一二三四五六七八九十百", "一二三四五六七八九十"),
        ("一二三四五六七八九十A路", "一二三四五六七八九十A"),
        ("  G\u{ad}4\t  京港澳\n高速\0", "G4 京港澳 高速 "),
        ("😀😀😀😀😀😀😀😀", "😀😀😀😀😀😀😀"),
        ("абвгдежзийклм", "абвгдежзийкл  "),
        (" \n\u{200b}", "左转"),
    ]
    .into_iter()
    .enumerate()
    {
        let event = Host(TurnChanged(ROUTE, turn(1, 100, source)));
        let mut actions = b.on_event(now, event);
        if index == 0 {
            assert_eq!(actions.remove(0), SetNaviModule(Running));
        }
        assert_eq!(
            actions,
            [SendNextTurn(turn(
                if index == 0 { 1 } else { 2 },
                100,
                expected
            ))]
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
        [SetNaviModule(Running), SendNextTurn(turn(1, 100, "人民路"))]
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
        [SendNextTurn(turn(2, 200, "新街"))]
    );
    assert!(b.on_event(due + Duration::from_secs(1), TICK).is_empty());
}

#[test]
fn stop_suppresses_refresh_and_start_replays_only_the_latest_valid_card() {
    let now = Instant::now();
    let mut b = ready(now);
    assert_eq!(
        b.on_event(now, change(400)),
        [SetNaviModule(Running), SendNextTurn(turn(1, 400, "人民路"))]
    );
    assert!(b.on_event(now, TbtSubscription(true)).is_empty());
    assert!(b.on_event(now, TbtSubscription(false)).is_empty());
    assert!(b.on_event(now, change(320)).is_empty());
    assert!(b.on_event(now, change(300)).is_empty());
    assert_eq!(b.next_deadline(), None);
    let later = now + Duration::from_secs(15);
    assert!(b.on_event(later, TICK).is_empty());
    assert_eq!(
        b.on_event(later, TbtSubscription(true)),
        [SendNextTurn(turn(1, 300, "人民路"))]
    );
    assert!(b.on_event(later, TbtSubscription(true)).is_empty());
    assert!(b.on_event(later + Duration::from_secs(2), TICK).is_empty());
}

#[test]
fn pending_turn_cancels_distance_without_hiding_or_replaying() {
    let now = Instant::now();
    let later = now + Duration::from_secs(20);
    for stop in [false, true] {
        let mut b = ready(now);
        b.on_event(now, change(400));
        assert!(b.on_event(now, change(390)).is_empty());
        assert!(b.on_event(now, Host(TurnPending(ROUTE))).is_empty());
        assert_eq!(b.next_deadline(), None);
        assert!(b.on_event(later, TICK).is_empty());
        if stop {
            assert!(b.on_event(later, TbtSubscription(false)).is_empty());
        }
        assert!(b.on_event(later, TbtSubscription(true)).is_empty());
        assert_eq!(
            b.on_event(later, change(300)),
            [SendNextTurn(turn(if stop { 1 } else { 2 }, 300, "人民路"))]
        );
        assert_eq!(b.next_deadline(), None);
    }
}

#[test]
fn pending_card_still_needs_end_and_a_hidden_card_can_show_without_another_nudge() {
    let now = Instant::now();
    let mut b = ready(now);
    b.on_event(now, change(400));
    b.on_event(now, Host(TurnPending(ROUTE)));
    assert_eq!(b.on_event(now, Host(TurnHidden(ROUTE))).len(), 1);
    assert_eq!(
        b.on_event(now, change(390)),
        [SendNextTurn(turn(1, 390, "人民路"))]
    );
    b.on_event(now, Host(TurnPending(ROUTE)));
    assert_eq!(
        b.on_event(now, Host(SourceChanged)),
        [end_turn(), SetNaviModule(Idle)]
    );
    assert_eq!(b.next_deadline(), None);
}

#[test]
fn cancellation_and_source_changes_cannot_replay_stale_turns() {
    let start = Instant::now();
    for cancel in [
        Host(TurnPending(ROUTE)),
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
fn late_honda_identification_stops_the_route_even_during_a_prompt() {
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
        assert_eq!(
            b.on_event(now, Host(RouteEnded(ROUTE))),
            [SetNaviModule(Idle)]
        );
        if prompt {
            assert!(b.on_event(now, TtsEnded).is_empty());
        }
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
fn late_honda_identification_after_lock_flags_mismatch_without_mutating() {
    let now = Instant::now();
    let mut b = ProfileBehavior::new(Subscriptions::default());
    b.lock_profile();
    assert_eq!(b.on_event(now, TtsStarting), [EmitTtsInit]);
    assert!(b
        .on_event(now, ChannelId(Some("20772104".into())))
        .is_empty());
    assert!(b.take_profile_mismatch());
    assert!(!b.take_profile_mismatch());
    assert!(!b.tts_requires_navi());
    assert_eq!(b.profile().channel, None);
}

#[test]
fn cached_channel_hint_pins_profile_without_spoofing_reported_channel() {
    let mut b =
        ProfileBehavior::new(Subscriptions::default()).with_cached_channel(Some("20772104"));
    b.lock_profile();
    assert_eq!(b.profile().channel, Some("20772104"));
    assert!(b.tts_requires_navi());
    assert!(b
        .explain()
        .contains("reported_channel=<none> matched_profile=honda/20772104"));

    b.on_event(Instant::now(), ChannelId(Some("20772104".into())));
    assert!(!b.take_profile_mismatch());
    assert!(b
        .explain()
        .contains("reported_channel=20772104 matched_profile=honda/20772104"));

    // Two unknown IDs resolve to the same generic profile; no reconnect needed.
    let mut generic =
        ProfileBehavior::new(Subscriptions::default()).with_cached_channel(Some("11111111"));
    generic.lock_profile();
    generic.on_event(Instant::now(), ChannelId(Some("22222222".into())));
    assert!(!generic.take_profile_mismatch());

    // A conflicting headunit profile flags mismatch for one reconnect.
    generic.on_event(Instant::now(), ChannelId(Some("20772104".into())));
    assert!(generic.take_profile_mismatch());
    assert_eq!(generic.profile().channel, None);
}

#[test]
fn late_honda_identification_keeps_a_valid_subscription_and_never_drops_navi() {
    let now = Instant::now();
    for generic_show in [false, true] {
        let mut b = ProfileBehavior::new(Subscriptions {
            navigation: true,
            media: false,
        });
        b.on_event(now, TbtSubscription(true));
        b.on_event(now, Host(RouteStarted(ROUTE)));
        if generic_show {
            let show = turn(1, 200, "人民路");
            assert_eq!(
                b.on_event(now, Host(TurnChanged(ROUTE, show.clone()))),
                [SendNextTurn(show)]
            );
        }
        assert!(b
            .on_event(now, ChannelId(Some("20772104".into())))
            .is_empty());
        assert_eq!(
            b.on_event(now, change(180)),
            [SetNaviModule(Running), SendNextTurn(turn(1, 180, "人民路"))]
        );
    }
}

#[test]
fn only_route_end_stops_shared_navi_regardless_of_prompt_order() {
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
            if !route_ends_first {
                assert!(b.on_event(now, TtsEnded).is_empty());
            }
            assert_eq!(b.on_event(now, end), [SetNaviModule(Idle)]);
            if route_ends_first {
                assert!(b.on_event(now, TtsEnded).is_empty());
            }
        }
    }
}

#[test]
fn a_valid_subscription_needs_no_second_start_and_ignores_echoes() {
    let now = Instant::now();
    let mut b = subscribed(now);
    assert_eq!(
        b.on_event(now, Host(RouteStarted(ROUTE))),
        [SetNaviModule(Running)]
    );
    assert_eq!(
        b.on_event(now, change(400)),
        [SetNaviModule(Running), SendNextTurn(turn(1, 400, "人民路"))]
    );
    for event in [
        TbtSubscription(true),
        Host(RouteStarted(ROUTE)),
        ChannelId(Some("20772104".into())),
        TbtSubscription(true),
    ] {
        assert!(b.on_event(now, event).is_empty());
    }
    assert_eq!(b.next_deadline(), None);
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
        [SetNaviModule(Running), SendNextTurn(turn(1, 80, "人民路"))]
    );
}

#[test]
fn a_new_route_reacquires_focus_before_the_previous_prompt_finishes() {
    let now = Instant::now();
    let mut b = ready(now);
    b.on_event(now, change(200));
    assert_eq!(b.on_event(now, TtsStarting), [EmitTtsInit]);
    assert_eq!(
        b.on_event(now, Host(RouteEnded(ROUTE))),
        [end_turn(), SetNaviModule(Idle)]
    );

    let next = RouteId(2);
    assert_eq!(
        b.on_event(now, Host(RouteStarted(next))),
        [SetNaviModule(Running)]
    );
    assert_eq!(
        b.on_event(now, Host(TurnChanged(next, turn(1, 120, "新街")))),
        [SetNaviModule(Running), SendNextTurn(turn(1, 120, "新街"))]
    );
    assert!(b.on_event(now, TtsEnded).is_empty());
    assert!(b.on_event(now + Duration::from_secs(2), TICK).is_empty());
}

#[test]
fn a_standalone_prompt_still_returns_to_idle() {
    let now = Instant::now();
    let mut b = subscribed(now);
    assert_eq!(
        b.on_event(now, TtsStarting),
        [SetNaviModule(Running), EmitTtsInit]
    );
    assert!(b.on_event(now, Host(SourceChanged)).is_empty());
    assert_eq!(b.on_event(now, TtsEnded), [SetNaviModule(Idle)]);
}

#[test]
fn road_direction_distance_jump_and_long_silence_only_update_the_card() {
    let now = Instant::now();
    let mut b = ready(now);
    b.on_event(now, change(100));
    assert_eq!(
        b.on_event(now, change(140)),
        [SendNextTurn(turn(2, 140, "人民路"))]
    );
    let mut next = turn(1, 80, "人民路");
    next.next_turn = 4;
    let event = Host(TurnChanged(ROUTE, next.clone()));
    next.action = 2;
    assert_eq!(b.on_event(now, event), [SendNextTurn(next)]);
    for second in 1..=25 {
        let at = now + Duration::from_secs(second);
        let distance = 400 - second as i32 * 10;
        assert_eq!(
            b.on_event(at, change(distance)),
            [SendNextTurn(turn(2, distance, "人民路"))]
        );
        assert_eq!(b.next_deadline(), None);
    }
    let later = now + Duration::from_secs(60);
    assert_eq!(
        b.on_event(later, change(120)),
        [SendNextTurn(turn(2, 120, "人民路"))]
    );
}

#[test]
fn honda_only_sends_changes_and_cancels_reverted_distance_updates() {
    let now = Instant::now();
    let mut b = ready(now);
    let at = |s| now + Duration::from_secs(s);
    b.on_event(now, change(30));
    assert_eq!(b.next_deadline(), None);
    assert!(b.on_event(now, change(29)).is_empty());
    assert_eq!(b.next_deadline(), Some(at(1)));
    assert!(b.on_event(now, change(30)).is_empty());
    assert_eq!(b.next_deadline(), None);
    for second in [1, 2, 10, 30] {
        assert!(b.on_event(at(second), TICK).is_empty());
        assert!(b.on_event(at(second), change(30)).is_empty());
        assert_eq!(b.next_deadline(), None);
    }
    assert_eq!(
        b.on_event(at(31), change(28)),
        [SendNextTurn(turn(2, 28, "人民路"))]
    );
    assert_eq!(b.next_deadline(), None);
}

#[test]
fn other_profiles_keep_host_actions_and_have_no_navigation_timer() {
    let now = Instant::now();
    let mut b = ProfileBehavior::new(Subscriptions::default());
    b.on_event(now, ChannelId(Some("20772105".into())));
    b.on_event(now, TbtSubscription(true));
    assert_eq!(
        b.on_event(now, Host(RouteStarted(ROUTE))),
        [SetNaviModule(Running)]
    );
    for action in [1, 1, 2] {
        let card = turn(action, 100, "R1");
        assert_eq!(
            b.on_event(now, Host(TurnChanged(ROUTE, card.clone()))),
            [SendNextTurn(card)]
        );
        assert!(b.on_event(now, Host(TurnPending(ROUTE))).is_empty());
        assert_eq!(b.next_deadline(), None);
    }
}

#[test]
fn generic_route_exit_hides_only_a_still_visible_turn() {
    let now = Instant::now();
    for end in [Host(RouteEnded(ROUTE)), Host(SourceChanged)] {
        for prior in [
            Host(TurnPending(ROUTE)),
            Host(TurnHidden(ROUTE)),
            TbtSubscription(false),
        ] {
            let mut b = ProfileBehavior::new(Subscriptions {
                navigation: true,
                media: false,
            });
            b.on_event(now, TbtSubscription(true));
            b.on_event(now, Host(RouteStarted(ROUTE)));
            let card = turn(1, 100, "Main");
            assert_eq!(
                b.on_event(now, Host(TurnChanged(ROUTE, card.clone()))),
                [SendNextTurn(card)]
            );
            let visible = matches!(prior, Host(TurnPending(_)));
            b.on_event(now, prior);
            b.on_event(now, TbtSubscription(true));
            let mut expected = Vec::new();
            if visible {
                expected.push(SendNextTurn(NextTurn {
                    action: 3,
                    next_turn: 24,
                    road_name: String::new(),
                    total_distance: 0,
                    remaining_distance: 0,
                    detail: TurnDetail::TimeSeconds(0),
                }));
            }
            expected.push(SetNaviModule(Idle));
            assert_eq!(b.on_event(now, end.clone()), expected);
        }
    }
}

#[test]
fn late_identification_does_not_restore_navi_after_route_exit() {
    let now = Instant::now();
    for end in [Host(RouteEnded(ROUTE)), Host(SourceChanged)] {
        let mut b = ProfileBehavior::new(Subscriptions::default());
        b.on_event(now, Host(RouteStarted(ROUTE)));
        assert_eq!(b.on_event(now, TtsStarting), [EmitTtsInit]);
        assert_eq!(b.on_event(now, end), [SetNaviModule(Idle)]);
        assert!(b
            .on_event(now, ChannelId(Some("20772104".into())))
            .is_empty());
        assert!(b.on_event(now, TtsEnded).is_empty());
    }
}

#[test]
fn late_identification_hides_a_card_received_without_route_start() {
    let now = Instant::now();
    for end in [Host(RouteEnded(ROUTE)), Host(SourceChanged)] {
        let mut b = ProfileBehavior::new(Subscriptions {
            navigation: true,
            media: false,
        });
        b.on_event(now, TbtSubscription(true));
        let card = turn(1, 100, "Main");
        assert_eq!(
            b.on_event(now, Host(TurnChanged(ROUTE, card.clone()))),
            [SendNextTurn(card)]
        );
        assert!(b
            .on_event(now, ChannelId(Some("20772104".into())))
            .is_empty());
        assert_eq!(b.on_event(now, end), [end_turn(), SetNaviModule(Idle)]);
        assert!(b.on_event(now, Host(SourceChanged)).is_empty());
    }
}

use openlife_md::{
    link::Event as MdEvent,
    service::HU_DATA_SUBSCRIBE_START,
    subscription::{MEDIA, TURN_BY_TURN},
    NavigationCommit,
    NavigationResult::{Applied, NotReady, NotSubscribed},
    NavigationStatus::{Idle, Running},
    NavigationSubscription, NextTurn, TurnDetail,
};
use openlife_quirks::{
    policies::navigation::{
        Action::{self, SendTurn, SetModule},
        Event::{self, *},
        NavigationPolicy, RouteId,
    },
    Matcher,
};
use std::time::Duration;

const A: RouteId = RouteId(1);
const B: RouteId = RouteId(2);
const SHOW: i32 = 1;
const UPDATE: i32 = 2;
const HIDE: i32 = 3;

fn turn(action: i32, distance: i32) -> NextTurn {
    NextTurn {
        action,
        next_turn: 7,
        road_name: "River Road".into(),
        total_distance: 900,
        remaining_distance: distance,
        detail: TurnDetail::TimeSeconds(distance / 10),
    }
}

fn show(distance: i32) -> Action {
    SendTurn(turn(SHOW, distance))
}

fn snapshot(sequence: u64, active: bool) -> NavigationSubscription {
    NavigationSubscription { sequence, active }
}

fn start(sequence: u64) -> Event {
    Subscription(snapshot(sequence, true))
}

fn applied(sequence: u64, active: bool) -> Event {
    Event::Result(Applied(NavigationCommit {
        subscription: snapshot(sequence, active),
    }))
}

struct Driver(NavigationPolicy);

impl Driver {
    fn honda() -> Self {
        let matcher = Matcher::default();
        let config = matcher
            .matched(Some("20772104"))
            .unwrap()
            .navigation
            .unwrap();
        Self(NavigationPolicy::new(config))
    }

    fn waiting() -> Self {
        let mut p = Self::honda();
        p.step(0, start(1), []);
        p.step(0, RouteStarted(A), [SetModule(Running)]);
        p.step(0, TurnChanged(A, turn(SHOW, 800)), []);
        p.step(0, applied(1, true), []);
        p.deadline(Some(1500));
        p
    }

    #[track_caller]
    fn step<const N: usize>(&mut self, ms: u64, event: Event, expected: [Action; N]) {
        assert_eq!(self.0.handle(Duration::from_millis(ms), event), expected);
    }

    #[track_caller]
    fn hide(&mut self, ms: u64, event: Event) {
        let actions = self.0.handle(Duration::from_millis(ms), event);
        assert!(
            matches!(
                actions.as_slice(),
                [SendTurn(NextTurn { action: HIDE, .. })]
            ),
            "expected a single HIDE, got {actions:?}"
        );
    }

    #[track_caller]
    fn deadline(&self, ms: Option<u64>) {
        assert_eq!(self.0.next_deadline(), ms.map(Duration::from_millis));
    }
}

#[test]
fn mazda_and_unmatched_channels_have_no_navigation_policy() {
    let matcher = Matcher::default();
    assert!(matcher
        .matched(Some("20622111"))
        .unwrap()
        .navigation
        .is_none());
    for channel in [None, Some("unknown"), Some("207721040")] {
        assert!(matcher
            .matched(channel)
            .and_then(|p| p.navigation)
            .is_none());
    }
}

#[test]
fn only_effective_navigation_notifications_drive_the_policy() {
    for module in [MEDIA, TURN_BY_TURN] {
        let raw = MdEvent::Subscription {
            service: HU_DATA_SUBSCRIBE_START,
            entries: vec![openlife_md::Subscription {
                module,
                supported: None,
                frequency: None,
            }],
        };
        assert!(Event::from_md(&raw).is_none());
    }
    assert!(matches!(
        Event::from_md(&MdEvent::NavigationReady),
        Some(Ready)
    ));
    for value in [snapshot(1, true), snapshot(2, false)] {
        let md = MdEvent::NavigationSubscription(value);
        assert!(matches!(Event::from_md(&md), Some(Subscription(s)) if s == value));
    }
}

#[test]
fn without_a_subscription_only_start_releases_the_latest_turn() {
    let mut p = Driver::honda();
    p.step(0, RouteStarted(A), [SetModule(Running)]);
    p.step(1, TurnChanged(A, turn(SHOW, 800)), []);
    p.step(2, applied(0, false), []);
    p.deadline(None);
    p.step(10, TurnChanged(A, turn(UPDATE, 700)), []);
    p.step(5000, Tick, []);
    p.step(5001, start(1), [show(700)]);
    p.step(5002, applied(1, true), []);
    let update = turn(UPDATE, 600);
    p.step(5003, TurnChanged(A, update.clone()), [SendTurn(update)]);
    p.step(5004, applied(1, true), []);
    p.step(5005, start(2), [show(600)]);
    p.step(5006, applied(2, true), []);
    p.step(5007, start(3), [show(600)]);
    p.step(5008, applied(3, true), []);
}

#[test]
fn externally_running_module_requires_both_edges_even_under_pressure() {
    let mut p = Driver::honda();
    p.step(0, ModuleChanged(Running), []);
    p.step(1, start(1), []);
    p.step(2, RouteStarted(A), [SetModule(Idle)]);
    p.step(3, QueueFull, []);
    p.step(4, TurnChanged(A, turn(SHOW, 800)), []);
    p.step(5, Ready, [SetModule(Idle)]);
    p.step(6, applied(1, true), [SetModule(Running)]);
    p.step(7, TurnChanged(A, turn(UPDATE, 600)), []);
    p.step(7, start(2), []);
    p.step(8, applied(2, true), []);
    p.deadline(Some(1508));
    p.step(9, start(3), [show(600)]);
    p.deadline(None);
    p.step(10, applied(3, true), []);
}

#[test]
fn start_already_in_running_commit_is_stale_even_if_delivered_late() {
    let mut p = Driver::honda();
    p.step(0, RouteStarted(A), [SetModule(Running)]);
    p.step(1, TurnChanged(A, turn(SHOW, 800)), []);
    p.step(10, applied(1, true), []);
    p.deadline(Some(1510));
    p.step(20, start(1), []);
    p.step(30, start(2), [show(800)]);
    p.step(31, applied(2, true), []);
}

#[test]
fn start_between_commit_and_receipt_releases_show_only_after_receipt() {
    for (sequence, active) in [(0, false), (1, true)] {
        let mut p = Driver::honda();
        if active {
            p.step(0, start(1), []);
        }
        p.step(1, RouteStarted(A), [SetModule(Running)]);
        p.step(2, TurnChanged(A, turn(SHOW, 800)), []);
        // The writer committed at 3 ms. The host sees START before the receipt.
        p.step(3, start(sequence + 1), []);
        p.step(3, TurnChanged(A, turn(UPDATE, 400)), []);
        p.step(3, applied(sequence, active), [show(400)]);
        p.deadline(None);
        p.step(6, applied(sequence + 1, true), []);
    }
}

#[test]
fn stale_start_timeout_rebuilds_one_show_at_the_exact_deadline() {
    let mut p = Driver::waiting();
    p.step(500, TurnChanged(A, turn(UPDATE, 600)), []);
    p.step(1400, TurnChanged(A, turn(UPDATE, 350)), []);
    p.step(1499, Tick, []);
    p.deadline(Some(1500));
    p.step(1500, Tick, [show(350)]);
    p.deadline(None);
    p.step(1501, applied(1, true), []);
    p.step(3000, Tick, []);
}

#[test]
fn stop_cancels_the_timeout_and_an_older_start_cannot_rearm_it() {
    let mut p = Driver::waiting();
    p.step(100, Subscription(snapshot(2, false)), []);
    p.deadline(None);
    p.step(101, start(1), []);
    p.step(200, TurnChanged(A, turn(UPDATE, 250)), []);
    p.step(1500, Tick, []);
    p.step(1501, start(3), [show(250)]);
    p.step(1502, applied(3, true), []);
}

#[test]
fn newer_stop_wins_over_a_delayed_running_receipt() {
    let mut p = Driver::honda();
    p.step(0, start(1), []);
    p.step(1, RouteStarted(A), [SetModule(Running)]);
    p.step(2, TurnChanged(A, turn(SHOW, 800)), []);
    p.step(3, Subscription(snapshot(2, false)), []);
    p.step(3, applied(1, true), []);
    p.deadline(None);
    p.step(1504, Tick, []);
    p.step(1505, start(3), [show(800)]);
    p.step(1506, applied(3, true), []);
}

#[test]
fn retries_wait_for_ready_and_rebuild_the_unsent_show() {
    let mut p = Driver::honda();
    p.step(0, RouteStarted(A), [SetModule(Running)]);
    p.step(1, Event::Result(NotReady), []);
    p.step(2, TurnChanged(A, turn(SHOW, 800)), []);
    p.step(3, Tick, []);
    p.step(4, Ready, [SetModule(Running)]);
    p.step(5, applied(0, false), []);
    p.step(6, start(1), [show(800)]);
    p.step(7, QueueFull, []);
    p.step(8, TurnChanged(A, turn(UPDATE, 600)), []);
    p.step(9, TurnChanged(A, turn(UPDATE, 500)), []);
    p.step(10, Ready, [show(500)]);
    p.step(11, TurnChanged(A, turn(UPDATE, 400)), []);
    p.step(12, TurnChanged(A, turn(UPDATE, 300)), []);
    p.step(13, applied(1, true), [SendTurn(turn(UPDATE, 300))]);
    p.step(14, applied(1, true), []);
    p.step(15, Ready, []);
}

#[test]
fn stop_invalidating_a_queued_turn_never_loses_a_newer_start() {
    for restart_before_result in [false, true] {
        let mut p = Driver::waiting();
        p.step(1, start(2), [show(800)]);
        p.step(2, Subscription(snapshot(3, false)), []);
        p.step(3, TurnChanged(A, turn(UPDATE, 450)), []);
        let rejected = Event::Result(NotSubscribed);
        if restart_before_result {
            p.step(4, start(4), []);
            p.step(5, rejected, [show(450)]);
        } else {
            p.step(4, rejected, []);
            p.step(5, start(4), [show(450)]);
        }
        p.step(6, applied(4, true), []);
    }
}

#[test]
fn hide_bypasses_the_wait_without_ending_the_route_or_replaying_old_data() {
    let mut p = Driver::waiting();
    p.hide(10, TurnHidden(A));
    p.step(11, applied(1, true), []);
    p.step(1500, Tick, []);
    p.step(1501, start(2), []);
    p.step(1502, TurnChanged(A, turn(UPDATE, 200)), [show(200)]);
    p.step(1503, applied(2, true), []);
}

#[test]
fn cancellation_during_the_wait_commits_idle_before_hide() {
    let mut p = Driver::waiting();
    p.step(10, RouteEnded(A), [SetModule(Idle)]);
    p.deadline(None);
    p.step(11, TurnChanged(A, turn(UPDATE, 300)), []);
    p.hide(12, applied(1, true));
    p.step(13, applied(1, true), []);
    p.step(1500, Tick, []);
    p.hide(1501, start(2));
    p.step(1502, applied(2, true), []);
}

#[test]
fn cancellation_without_a_subscription_does_not_send_a_turn() {
    let mut p = Driver::honda();
    p.step(0, RouteStarted(A), [SetModule(Running)]);
    p.step(1, applied(0, false), []);
    p.step(2, TurnChanged(A, turn(SHOW, 800)), []);
    p.step(3, RouteEnded(A), [SetModule(Idle)]);
    p.step(4, applied(0, false), []);
    p.step(2000, Tick, []);
}

#[test]
fn replacing_a_waiting_route_retriggers_and_retires_its_timer() {
    let mut p = Driver::waiting();
    p.step(100, RouteStarted(B), [SetModule(Idle)]);
    p.deadline(None);
    p.step(101, TurnChanged(B, turn(SHOW, 220)), []);
    p.step(102, applied(1, true), [SetModule(Running)]);
    p.step(103, applied(1, true), []);
    p.deadline(Some(1603));
    p.step(104, TurnChanged(A, turn(UPDATE, 100)), []);
    p.step(105, TurnHidden(A), []);
    p.step(106, RouteEnded(A), []);
    p.step(1500, Tick, []);
    p.deadline(Some(1603));
    p.step(1603, Tick, [show(220)]);
    p.step(1604, applied(1, true), []);
}

#[test]
fn a_new_route_waits_for_the_old_show_receipt_then_retriggers_without_hide() {
    let mut p = Driver::waiting();
    p.step(1, start(2), [show(800)]);
    p.step(2, RouteStarted(B), []);
    p.step(3, TurnChanged(B, turn(SHOW, 140)), []);
    p.step(4, applied(2, true), [SetModule(Idle)]);
    p.step(5, applied(2, true), [SetModule(Running)]);
    p.step(6, applied(2, true), []);
    p.step(7, start(3), [show(140)]);
    p.step(8, applied(3, true), []);
}

#[test]
fn source_change_clears_the_old_turn_but_keeps_the_connection_subscription() {
    let mut p = Driver::waiting();
    p.step(1, start(2), [show(800)]);
    p.step(2, applied(2, true), []);
    p.step(3, SourceChanged, [SetModule(Idle)]);
    p.hide(4, applied(2, true));
    p.step(5, applied(2, true), []);
    p.step(6, TurnChanged(A, turn(UPDATE, 500)), []);
    p.step(7, RouteStarted(B), [SetModule(Running)]);
    p.step(8, applied(2, true), []);
    p.deadline(Some(1508));
    p.step(9, TurnChanged(B, turn(SHOW, 100)), []);
    p.step(10, start(3), [show(100)]);
    p.step(11, applied(3, true), []);
}

#[test]
fn replacement_phone_can_start_a_route_while_the_previous_clear_is_pending() {
    let mut p = Driver::waiting();
    p.step(1, start(2), [show(800)]);
    p.step(2, applied(2, true), []);
    p.step(3, SourceChanged, [SetModule(Idle)]);
    p.step(4, RouteStarted(B), []);
    p.step(5, TurnChanged(B, turn(SHOW, 160)), []);
    p.step(6, applied(2, true), [SetModule(Running)]);
    p.hide(7, applied(2, true));
    p.step(8, start(3), []);
    p.step(8, applied(2, true), [show(160)]);
    p.step(9, applied(3, true), []);
}

#[test]
fn disconnect_discards_deadlines_pending_actions_and_subscription_sequence() {
    for pending in [false, true] {
        let mut p = Driver::waiting();
        if pending {
            p.step(1, start(2), [show(800)]);
        }
        p.step(2, Disconnected, []);
        p.deadline(None);
        p.step(1500, Tick, []);
        p.step(1501, RouteStarted(B), [SetModule(Running)]);
        p.step(1502, TurnChanged(B, turn(SHOW, 120)), []);
        p.step(1503, applied(0, false), []);
        p.deadline(None);
        p.step(1504, start(1), [show(120)]);
        p.step(1505, applied(1, true), []);
    }
}

#[test]
fn readiness_before_a_delayed_rejection_is_not_lost() {
    let mut p = Driver::honda();
    p.step(0, start(1), []);
    p.step(1, RouteStarted(A), [SetModule(Running)]);
    p.step(2, Ready, []);
    p.step(3, Event::Result(NotReady), [SetModule(Running)]);
    p.step(4, QueueFull, []);
    p.deadline(None);
    p.step(2000, Ready, [SetModule(Running)]);
    p.deadline(None);
    p.step(2010, applied(1, true), []);
    p.deadline(Some(3510));
}

#[test]
fn a_visible_turn_is_cleared_if_the_next_route_ends_before_its_first_turn() {
    for end in [SourceChanged, RouteEnded(B)] {
        let mut p = Driver::waiting();
        p.step(1, start(2), [show(800)]);
        p.step(2, applied(2, true), []);
        p.step(3, RouteStarted(B), [SetModule(Idle)]);
        let replay = matches!(end, RouteEnded(_));
        p.step(4, end, []);
        p.hide(5, applied(2, true));
        p.step(6, applied(2, true), []);
        if replay {
            p.hide(7, start(3));
        } else {
            p.step(7, start(3), []);
        }
    }
}

#[test]
fn a_show_covers_only_starts_at_or_before_its_commit() {
    for sequence in [2, 3] {
        let mut p = Driver::waiting();
        p.step(1, start(2), [show(800)]);
        p.step(2, start(3), []);
        if sequence == 3 {
            p.step(3, applied(3, true), []);
        } else {
            p.step(3, applied(2, true), [show(800)]);
            p.step(4, applied(3, true), []);
        }
        p.step(
            5,
            TurnChanged(A, turn(UPDATE, 300)),
            [SendTurn(turn(UPDATE, 300))],
        );
        p.step(6, applied(3, true), []);
    }
}

#[test]
fn running_without_old_subscription_retriggers_but_never_times_out() {
    let mut p = Driver::honda();
    p.step(0, ModuleChanged(Running), []);
    p.step(1, RouteStarted(A), [SetModule(Idle)]);
    p.step(2, applied(0, false), [SetModule(Running)]);
    p.step(3, applied(0, false), []);
    p.step(4, TurnChanged(A, turn(UPDATE, 350)), []);
    p.deadline(None);
    p.step(3000, Tick, []);
    p.step(3001, start(1), [show(350)]);
}

#[test]
fn media_start_leaves_the_existing_navigation_deadline_unchanged() {
    let mut p = Driver::waiting();
    let media = MdEvent::Subscription {
        service: HU_DATA_SUBSCRIBE_START,
        entries: vec![openlife_md::Subscription {
            module: MEDIA,
            supported: None,
            frequency: None,
        }],
    };
    if let Some(event) = Event::from_md(&media) {
        p.step(700, event, []);
    }
    p.deadline(Some(1500));
    p.step(1499, Tick, []);
    p.step(1500, Tick, [show(800)]);
}

#[test]
fn custom_config_can_skip_the_idle_edge_and_change_the_deadline() {
    let mut p = Driver(NavigationPolicy::new(openlife_quirks::NavigationConfig {
        retrigger_on_new_route: false,
        stale_subscription_timeout_ms: 20,
    }));
    p.step(0, ModuleChanged(Running), []);
    p.step(1, start(1), []);
    p.step(2, RouteStarted(A), [SetModule(Running)]);
    p.step(3, TurnChanged(A, turn(UPDATE, 80)), []);
    p.step(4, applied(1, true), []);
    p.deadline(Some(24));
    p.step(24, Tick, [show(80)]);
}

#[test]
fn a_rejected_end_hide_cannot_leak_into_a_new_route() {
    for delayed in [false, true] {
        let mut p = Driver::waiting();
        p.step(1, start(2), [show(800)]);
        p.step(2, applied(2, true), []);
        p.step(3, RouteEnded(A), [SetModule(Idle)]);
        p.hide(4, applied(2, true));
        p.step(5, Subscription(snapshot(3, false)), []);
        if delayed {
            p.step(6, RouteStarted(B), []);
            p.step(7, Event::Result(NotSubscribed), [SetModule(Running)]);
        } else {
            p.step(6, Event::Result(NotSubscribed), []);
            p.step(7, RouteStarted(B), [SetModule(Running)]);
        }
        p.step(8, applied(3, false), []);
        p.step(9, start(4), []);
        p.step(10, TurnChanged(B, turn(UPDATE, 90)), [show(90)]);
    }
}

#[test]
fn resubscription_without_a_replacement_turn_still_clears_the_hud() {
    let mut p = Driver::waiting();
    p.step(1, RouteEnded(A), [SetModule(Idle)]);
    p.step(2, Subscription(snapshot(2, false)), []);
    p.step(3, applied(2, false), []);
    p.step(
        4,
        start(3),
        [SendTurn(NextTurn {
            action: HIDE,
            next_turn: 0x18,
            road_name: String::new(),
            total_distance: 0,
            remaining_distance: 0,
            detail: TurnDetail::TimeSeconds(0),
        })],
    );
    p.step(5, applied(3, true), []);
}

#[test]
fn source_clear_survives_maneuver_hide() {
    let mut p = Driver::waiting();
    p.step(1, start(2), [show(800)]);
    p.step(2, applied(2, true), []);
    p.step(3, SourceChanged, [SetModule(Idle)]);
    p.step(4, RouteStarted(B), []);
    p.step(5, TurnChanged(B, turn(SHOW, 160)), []);
    p.step(6, applied(2, true), [SetModule(Running)]);
    p.hide(7, applied(2, true));
    p.step(8, TurnHidden(B), []);
    p.step(9, Subscription(snapshot(3, false)), []);
    p.step(10, Event::Result(NotSubscribed), []);
    p.step(11, TurnChanged(B, turn(UPDATE, 90)), []);
    p.hide(12, start(4));
    p.step(13, applied(4, true), [show(90)]);
}

#[test]
fn only_tick_releases_a_due_turn() {
    let mut p = Driver::waiting();
    p.step(1500, TurnChanged(A, turn(UPDATE, 100)), []);
    p.deadline(Some(1500));
    p.step(1500, Tick, [show(100)]);
}

#[test]
fn end_hide_replays_only_for_starts_after_its_commit() {
    for sequence in [1, 2] {
        let mut p = Driver::waiting();
        p.step(1, RouteEnded(A), [SetModule(Idle)]);
        p.hide(2, applied(1, true));
        p.step(3, start(2), []);
        if sequence == 1 {
            p.hide(4, applied(1, true));
            p.step(5, applied(2, true), []);
        } else {
            p.step(4, applied(2, true), []);
        }
        p.step(6, RouteStarted(B), [SetModule(Running)]);
        p.step(7, applied(2, true), []);
        p.step(8, start(3), []);
        p.step(9, TurnChanged(B, turn(UPDATE, 90)), [show(90)]);
    }
}

#[test]
fn switching_source_during_an_older_routes_show_clears_only_an_applied_turn() {
    let c = RouteId(3);
    for accepted in [true, false] {
        let mut p = Driver::waiting();
        p.step(1, start(2), [show(800)]);
        p.step(2, RouteStarted(B), []);
        p.step(3, SourceChanged, []);
        p.step(4, RouteStarted(c), []);
        p.step(5, TurnChanged(c, turn(UPDATE, 90)), []);
        if accepted {
            p.step(6, applied(2, true), [SetModule(Idle)]);
            p.step(7, applied(2, true), [SetModule(Running)]);
            p.hide(8, applied(2, true));
            p.step(9, applied(2, true), []);
        } else {
            p.step(6, Subscription(snapshot(3, false)), []);
            p.step(7, Event::Result(NotSubscribed), [SetModule(Idle)]);
            p.step(8, applied(3, false), [SetModule(Running)]);
            p.step(9, applied(3, false), []);
        }
        p.step(10, start(4), [show(90)]);
    }
}

impl Driver {
    fn shared() -> Self {
        let matcher = Matcher::default();
        let profile = matcher.matched(Some("20772104")).unwrap();
        Self(NavigationPolicy::from_profile(profile))
    }
}

#[test]
fn first_prompt_waits_for_running_and_replaces_an_unexpired_tail() {
    let mut p = Driver::shared();
    p.step(0, TtsStarting, [SetModule(Running)]);
    assert!(!p.0.tts_ready());
    p.step(1, QueueFull, []);
    assert!(!p.0.tts_ready());
    p.step(20, Ready, [SetModule(Running)]);
    p.step(30, applied(0, false), []);
    assert!(p.0.tts_ready());
    p.step(40, TtsEndWritten, []);
    p.deadline(Some(340));
    p.step(339, TtsStarting, []);
    p.deadline(None);
    p.step(340, Tick, []);
    p.step(400, TtsEndWritten, []);
    p.step(699, Tick, []);
    p.step(700, Tick, [SetModule(Idle)]);
    p.step(701, TtsStarting, []);
    assert!(!p.0.tts_ready());
    p.step(702, applied(0, false), [SetModule(Running)]);
    p.step(703, applied(0, false), []);
    assert!(p.0.tts_ready());
}

#[test]
fn fresh_prompt_edge_keeps_the_original_subscription_clock_and_can_only_be_used_once() {
    let mut p = Driver::shared();
    p.step(0, start(1), []);
    p.step(5, TtsStarting, [SetModule(Running)]);
    p.step(10, applied(1, true), []);
    p.step(1000, RouteStarted(A), []);
    p.step(1010, TurnChanged(A, turn(UPDATE, 300)), []);
    p.deadline(Some(1510));
    p.step(1509, Tick, []);
    p.step(1510, Tick, [show(300)]);
    p.step(1511, applied(1, true), []);
    p.step(1520, RouteStarted(B), [SetModule(Idle)]);
    p.step(1530, applied(1, true), [SetModule(Running)]);
    p.step(1540, applied(1, true), []);
    assert!(p.0.tts_ready());
}

#[test]
fn rearm_age_uses_the_rise_not_the_latest_prompt_and_zero_forces_both_edges() {
    for (age, window, reusable) in [(4999, 5000, true), (5000, 5000, false), (10, 0, false)] {
        let mut profile = Matcher::default()
            .matched(Some("20772104"))
            .unwrap()
            .clone();
        profile.navi_module.as_mut().unwrap().fresh_rearm_window_ms = window;
        let mut p = Driver(NavigationPolicy::from_profile(&profile));
        p.step(0, TtsStarting, [SetModule(Running)]);
        p.step(100, applied(0, false), []);
        p.step(101, TtsEndWritten, []);
        p.step(102, TtsStarting, []);
        let at = 100 + age;
        if reusable {
            p.step(at, RouteStarted(A), []);
            // A second route cannot reuse even before A's first SHOW.
            p.step(at, RouteStarted(B), [SetModule(Idle)]);
        } else {
            p.step(at, RouteStarted(A), [SetModule(Idle)]);
        }
        p.step(at, applied(0, false), [SetModule(Running)]);
    }
}

#[test]
fn prompt_rise_can_receive_start_before_receipt_and_stop_cancels_fallback() {
    let mut p = Driver::shared();
    p.step(0, start(1), []);
    p.step(1, TtsStarting, [SetModule(Running)]);
    p.step(2, RouteStarted(A), []);
    p.step(3, TurnChanged(A, turn(SHOW, 80)), []);
    p.step(4, start(2), []);
    p.step(5, applied(1, true), [show(80)]);
    p.step(6, applied(2, true), []);
    p.step(7, RouteStarted(B), [SetModule(Idle)]);
    p.step(8, applied(2, true), [SetModule(Running)]);
    p.step(9, applied(2, true), []);
    p.step(10, TurnChanged(B, turn(UPDATE, 20)), []);
    p.step(11, Subscription(snapshot(3, false)), []);
    p.deadline(None);
    p.step(1600, Tick, []);
    p.step(1601, start(4), [show(20)]);
}

#[test]
fn route_end_hides_the_arrow_but_keeps_the_prompt_even_after_a_source_switch() {
    let mut p = Driver::shared();
    p.step(0, RouteStarted(A), [SetModule(Running)]);
    p.step(1, applied(0, false), []);
    p.step(2, start(1), []);
    p.step(3, TurnChanged(A, turn(SHOW, 12)), [show(12)]);
    p.step(4, applied(1, true), []);
    p.step(5, TtsStarting, []);
    p.hide(6, RouteEnded(A));
    p.step(7, applied(1, true), []);
    p.step(8, SourceChanged, []);
    p.step(9, TtsEndWritten, []);
    p.step(308, Tick, []);
    p.step(309, Tick, [SetModule(Idle)]);
}

#[test]
fn route_owns_module_after_tail_and_unshown_route_edge_is_reusable() {
    let mut p = Driver::shared();
    p.step(0, RouteStarted(A), [SetModule(Running)]);
    p.step(1, applied(0, false), []);
    p.step(2, TtsStarting, []);
    p.step(3, TtsEndWritten, []);
    p.step(303, Tick, []);
    p.step(304, RouteStarted(B), []);
    p.step(305, RouteEnded(B), [SetModule(Idle)]);
    p.step(306, applied(0, false), []);
    p.step(307, TtsStarting, [SetModule(Running)]);
    p.step(308, applied(0, false), []);
    p.step(309, TtsEndWritten, []);
    p.step(310, Disconnected, []);
    p.deadline(None);
    p.step(311, RouteStarted(A), [SetModule(Running)]);
}

#[test]
fn applied_show_consumes_a_route_rise_even_if_a_prompt_started_later() {
    let mut p = Driver::shared();
    p.step(0, RouteStarted(A), [SetModule(Running)]);
    p.step(1, applied(0, false), []);
    p.step(2, start(1), []);
    p.step(3, TurnChanged(A, turn(SHOW, 12)), [show(12)]);
    p.step(4, TtsStarting, []);
    p.step(5, RouteStarted(B), []);
    p.step(6, applied(1, true), [SetModule(Idle)]);
    p.step(7, applied(1, true), [SetModule(Running)]);
}

#[test]
fn shared_module_configuration_is_optional_and_round_trips() {
    let matcher = Matcher::default();
    let honda = matcher.matched(Some("20772104")).unwrap();
    let json = serde_json::to_value(honda).unwrap();
    assert_eq!(json["navi_module"]["tts_hangover_ms"], 300);
    assert_eq!(json["navi_module"]["fresh_rearm_window_ms"], 5000);
    assert_eq!(
        serde_json::from_value::<openlife_quirks::Profile>(json).unwrap(),
        *honda
    );
    let mazda = matcher.matched(Some("20622111")).unwrap();
    assert!(mazda.navi_module.is_none());
    let mut p = Driver(NavigationPolicy::from_profile(mazda));
    p.step(0, TtsStarting, []);
    assert!(p.0.tts_ready());
    p.step(1, TtsEndWritten, []);
    p.deadline(None);
}

#[test]
fn hide_in_flight_does_not_give_two_new_routes_the_same_edge() {
    let mut p = Driver::shared();
    p.step(0, start(1), []);
    p.step(1, RouteStarted(A), [SetModule(Running)]);
    p.step(2, applied(1, true), []);
    p.step(3, TurnChanged(A, turn(UPDATE, 200)), []);
    p.hide(4, TurnHidden(A));
    p.step(5, RouteStarted(B), []);
    p.step(6, RouteStarted(RouteId(3)), []);
    p.step(7, applied(1, true), [SetModule(Idle)]);
    p.step(8, applied(1, true), [SetModule(Running)]);
}

#[test]
fn source_change_alone_does_not_consume_an_unused_prompt_rise() {
    let mut p = Driver::shared();
    p.step(0, TtsStarting, [SetModule(Running)]);
    p.step(1, applied(0, false), []);
    p.step(2, SourceChanged, []);
    p.step(3, RouteStarted(B), []);
    p.step(4, start(1), []);
    p.step(5, TurnChanged(B, turn(UPDATE, 200)), [show(200)]);
}

use openlife_md::{
    KeyframeReason::{EncoderStart, QueueDrop, TransportBackpressure},
    VideoEvent::{KeyframeRequested, Paused, Reset, Started},
};
use openlife_quirks::{
    policies::video::{
        Action::RequestKeyframe,
        Event::{self, *},
        RequestId, SourceId, VideoRecoveryPolicy,
    },
    Matcher,
};
use std::time::Duration;

const A: SourceId = SourceId(1);
const B: SourceId = SourceId(2);
const EMPTY: Event = Tick { queue_empty: true };
const BACKLOG: Event = Tick { queue_empty: false };

struct Driver(VideoRecoveryPolicy);

impl Driver {
    fn honda() -> Self {
        let config = Matcher::default()
            .matched(Some("20772104"))
            .unwrap()
            .video_recovery
            .unwrap();
        Self(VideoRecoveryPolicy::new(config))
    }

    fn started() -> Self {
        let mut p = Self::honda();
        p.quiet(0, SourceAvailable(A));
        p.quiet(0, Md(Started));
        p
    }

    #[track_caller]
    fn quiet(&mut self, ms: u64, event: Event) {
        let actions = self.0.handle(Duration::from_millis(ms), event);
        assert!(
            actions.is_empty(),
            "unexpected actions at {ms} ms: {actions:?}"
        );
    }

    #[track_caller]
    fn request(&mut self, ms: u64, event: Event, expected: SourceId) -> RequestId {
        let actions = self.0.handle(Duration::from_millis(ms), event);
        let [RequestKeyframe { source, id }] = actions.as_slice() else {
            panic!("expected one keyframe request at {ms} ms, got {actions:?}");
        };
        assert_eq!(*source, expected);
        self.deadline(None);
        *id
    }

    #[track_caller]
    fn deadline(&self, ms: Option<u64>) {
        assert_eq!(self.0.next_deadline(), ms.map(Duration::from_millis));
    }
}

#[test]
fn only_an_empty_tick_can_refresh_a_still_frame_after_two_seconds() {
    let mut p = Driver::started();
    p.quiet(100, Md(Started));
    p.deadline(None);
    p.quiet(5000, EMPTY);
    p.quiet(5000, PhoneIdrAccepted(A));
    p.deadline(Some(7000));
    p.quiet(6999, EMPTY);
    p.quiet(7000, Md(Started));
    let id = p.request(7000, EMPTY, A);
    p.quiet(7100, RequestFinished(id));
    p.deadline(Some(8500));
    p.quiet(8499, BACKLOG);
    p.request(8500, BACKLOG, A);
}

#[test]
fn backlog_defers_refresh_in_short_steps_and_a_new_idr_restarts_the_clock() {
    let mut p = Driver::started();
    p.quiet(0, PhoneIdrAccepted(A));
    p.quiet(2000, BACKLOG);
    p.deadline(Some(2100));
    p.quiet(2099, EMPTY);
    p.quiet(2100, BACKLOG);
    p.deadline(Some(2200));
    p.quiet(2150, PhoneIdrAccepted(A));
    p.deadline(Some(4150));
    p.quiet(2200, EMPTY);
    p.quiet(4150, BACKLOG);
    p.deadline(Some(4250));
    p.request(4250, EMPTY, A);
}

#[test]
fn all_md_reasons_share_one_retry_clock_until_a_phone_idr_arrives() {
    for reason in [EncoderStart, QueueDrop, TransportBackpressure] {
        let mut p = Driver::started();
        let first = p.request(100, Md(KeyframeRequested(reason)), A);
        p.quiet(200, Md(KeyframeRequested(QueueDrop)));
        p.quiet(800, RequestFinished(first));
        p.quiet(900, Md(KeyframeRequested(TransportBackpressure)));
        p.quiet(1599, Md(KeyframeRequested(EncoderStart)));
        p.deadline(Some(1600));
        let retry = p.request(1600, BACKLOG, A);
        p.quiet(1601, RequestFinished(retry));
        p.deadline(Some(3100));
        p.quiet(1650, PhoneIdrAccepted(A));
        p.deadline(Some(3650));
        p.quiet(3100, EMPTY);
    }
}

#[test]
fn demand_waits_for_both_the_encoder_and_the_first_source() {
    let mut p = Driver::honda();
    p.quiet(0, Md(Started));
    p.quiet(1, Md(KeyframeRequested(EncoderStart)));
    p.deadline(None);
    p.quiet(2000, EMPTY);
    p.request(2001, SourceAvailable(A), A);

    for stop in [Paused, Reset] {
        let mut p = Driver::started();
        p.quiet(1, Md(stop));
        p.quiet(2, Md(KeyframeRequested(QueueDrop)));
        p.deadline(None);
        p.quiet(2000, EMPTY);
        p.request(2001, Md(Started), A);
    }
}

#[test]
fn a_pause_suspends_retries_without_losing_the_pending_demand() {
    let mut p = Driver::started();
    let id = p.request(0, Md(KeyframeRequested(QueueDrop)), A);
    p.quiet(10, RequestFinished(id));
    p.deadline(Some(1500));
    p.quiet(20, Md(Paused));
    p.deadline(None);
    p.quiet(1500, EMPTY);
    p.request(1501, Md(Started), A);
}

#[test]
fn an_idr_satisfies_a_refresh_but_does_not_reset_the_md_cooldown() {
    let mut p = Driver::started();
    p.quiet(0, PhoneIdrAccepted(A));
    let id = p.request(2000, EMPTY, A);
    p.quiet(2100, RequestFinished(id));
    p.quiet(2200, PhoneIdrAccepted(A));
    p.deadline(Some(4200));
    p.quiet(2300, Md(KeyframeRequested(TransportBackpressure)));
    p.deadline(Some(3500));
    p.quiet(3499, EMPTY);
    p.request(3500, BACKLOG, A);
}

#[test]
fn a_late_receipt_cannot_revive_demand_satisfied_by_an_idr() {
    let mut p = Driver::started();
    let id = p.request(0, Md(KeyframeRequested(EncoderStart)), A);
    p.quiet(100, PhoneIdrAccepted(A));
    p.quiet(1500, EMPTY);
    p.quiet(1600, RequestFinished(id));
    p.deadline(Some(2100));
    p.quiet(2099, EMPTY);
    p.request(2100, EMPTY, A);
}

#[test]
fn switching_sources_discards_old_demand_and_idr_history() {
    for retire_first in [false, true] {
        let mut p = Driver::started();
        p.quiet(0, PhoneIdrAccepted(A));
        if retire_first {
            p.quiet(1, SourceUnavailable(A));
            p.deadline(None);
        }
        p.quiet(2, SourceAvailable(B));
        p.deadline(None);
        p.quiet(3000, EMPTY);

        let id = p.request(3010, Md(KeyframeRequested(QueueDrop)), B);
        p.quiet(3020, RequestFinished(id));
        if retire_first {
            p.quiet(3030, SourceUnavailable(B));
        }
        p.quiet(3040, SourceAvailable(SourceId(3)));
        p.deadline(None);
        p.quiet(5000, EMPTY);
    }
}

#[test]
fn a_new_source_shares_the_cooldown_but_ignores_old_phone_events() {
    let mut p = Driver::started();
    let id = p.request(0, Md(KeyframeRequested(QueueDrop)), A);
    p.quiet(10, SourceAvailable(B));
    p.quiet(20, Md(KeyframeRequested(EncoderStart)));
    p.quiet(30, PhoneIdrAccepted(A));
    p.quiet(40, SourceUnavailable(A));
    p.quiet(50, RequestFinished(id));
    p.deadline(Some(1500));
    p.quiet(1499, EMPTY);
    p.request(1500, EMPTY, B);
}

#[test]
fn only_the_matching_receipt_releases_an_overdue_request_across_sources() {
    let mut p = Driver::started();
    let old = p.request(0, Md(KeyframeRequested(EncoderStart)), A);
    p.quiet(1, SourceAvailable(B));
    p.quiet(2, Md(KeyframeRequested(EncoderStart)));
    p.quiet(2000, EMPTY);
    p.deadline(None);
    let current = p.request(2100, RequestFinished(old), B);
    p.quiet(2200, RequestFinished(old));
    p.deadline(None);
    p.quiet(3600, EMPTY);
    p.request(3700, RequestFinished(current), B);
}

#[test]
fn disconnect_discards_pending_work_and_requires_fresh_encoder_and_source_events() {
    let mut p = Driver::started();
    p.quiet(0, PhoneIdrAccepted(A));
    let id = p.request(1, Md(KeyframeRequested(QueueDrop)), A);
    p.quiet(1, RequestFinished(id));
    p.deadline(Some(1501));
    p.quiet(2, Disconnected);
    p.deadline(None);
    p.quiet(3, SourceAvailable(B));
    p.quiet(4, Md(Started));
    p.deadline(None);
    p.quiet(3000, EMPTY);

    for (first, second) in [
        (SourceAvailable(B), Md(Started)),
        (Md(Started), SourceAvailable(B)),
    ] {
        let mut p = Driver::started();
        p.request(0, Md(KeyframeRequested(QueueDrop)), A);
        p.quiet(1, Disconnected);
        p.quiet(2, first);
        p.quiet(3, Md(KeyframeRequested(EncoderStart)));
        p.request(4, second, B);
    }
}

#[test]
fn a_short_refresh_interval_checks_the_queue_when_the_cooldown_ends() {
    let config = openlife_quirks::VideoRecoveryConfig::new(500, 1500).unwrap();
    let mut p = Driver(VideoRecoveryPolicy::new(config));
    p.quiet(0, SourceAvailable(A));
    p.quiet(0, Md(Started));
    let id = p.request(0, Md(KeyframeRequested(EncoderStart)), A);
    p.quiet(10, RequestFinished(id));
    p.quiet(100, PhoneIdrAccepted(A));
    p.quiet(600, EMPTY);
    p.deadline(Some(1500));
    p.quiet(1500, BACKLOG);
    p.deadline(Some(1600));
    p.request(1600, EMPTY, A);
}

#[test]
fn a_receipt_from_before_disconnect_cannot_finish_a_new_attempt() {
    let mut p = Driver::started();
    let old = p.request(0, Md(KeyframeRequested(EncoderStart)), A);
    p.quiet(1, Disconnected);
    p.quiet(2, SourceAvailable(B));
    p.quiet(3, Md(Started));
    let current = p.request(4, Md(KeyframeRequested(EncoderStart)), B);
    p.quiet(5, RequestFinished(old));
    p.quiet(1504, EMPTY);
    p.request(1505, RequestFinished(current), B);
}

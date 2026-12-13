use openlife_md::{
    KeyframeReason::*,
    SessionAction::RequestKeyframe,
    SessionBehavior,
    SessionEvent::{self, *},
    VideoEncoderState::*,
};
use openlife_profiles::{honda, Profile, ProfileBehavior};
use std::time::{Duration, Instant};

const EMPTY: SessionEvent = Tick {
    video_queue_empty: true,
};
const BUSY: SessionEvent = Tick {
    video_queue_empty: false,
};

fn honda_video(now: Instant) -> ProfileBehavior {
    let mut behavior = ProfileBehavior::new(Default::default());
    for event in [
        ChannelId(Some("20772104".into())),
        VideoStream(true),
        VideoEncoder(Started),
    ] {
        assert!(behavior.on_event(now, event).is_empty());
    }
    behavior
}

#[test]
fn only_the_selected_unit_enables_a_cap_and_recovery() {
    let base = Profile::generic().video;
    assert_eq!(base.max_frame_bytes, None);
    assert_eq!(base.queue, None);
    assert_eq!(base.recovery, None);
    assert_eq!(honda::base().video, base);
    let video = honda::hu_20772104().video;
    assert_eq!(video.max_frame_bytes, Some(580_000));
    let limits = video.queue.unwrap();
    assert_eq!(limits.max_bytes, 256 * 1024);
    assert_eq!(limits.max_age, Duration::from_millis(250));
    let recovery = video.recovery.unwrap();
    assert_eq!(recovery.refresh_after, Duration::from_secs(2));
    assert_eq!(recovery.retry_interval, Duration::from_millis(1500));
}

#[test]
fn only_idle_refreshes_check_the_queue_and_each_idr_restarts_the_clock() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut b = honda_video(start);
    assert!(b.on_event(start, VideoIdrSent).is_empty());
    assert_eq!(b.next_deadline(), Some(at(2000)));
    assert!(b.on_event(at(1999), EMPTY).is_empty());
    assert!(b.on_event(at(2000), BUSY).is_empty());
    assert_eq!(b.next_deadline(), Some(at(2100)));
    assert!(b.on_event(at(2100), BUSY).is_empty());
    assert_eq!(b.next_deadline(), Some(at(2200)));
    assert!(b.on_event(at(2150), VideoIdrSent).is_empty());
    assert_eq!(b.next_deadline(), Some(at(4150)));
    assert!(b.on_event(at(2200), EMPTY).is_empty());
    assert_eq!(b.on_event(at(4150), EMPTY), [RequestKeyframe]);
    assert_eq!(b.next_deadline(), Some(at(5650)));
    assert_eq!(b.on_event(at(5650), BUSY), [RequestKeyframe]);
}

#[test]
fn every_demand_shares_the_same_retry_deadline_even_after_an_idr_or_repeat_channel() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    for reason in [
        EncoderStart,
        QueueDrop,
        TransportBackpressure,
        EncoderReset,
        FrameTooLarge,
    ] {
        let mut b = honda_video(start);
        assert_eq!(
            b.on_event(start, VideoKeyframeDemand(reason)),
            [RequestKeyframe]
        );
        assert!(b.on_event(at(100), VideoIdrSent).is_empty());
        assert_eq!(b.next_deadline(), Some(at(2100)));
        assert!(b.on_event(at(200), VideoKeyframeDemand(reason)).is_empty());
        assert!(b
            .on_event(at(300), ChannelId(Some("20772104".into())))
            .is_empty());
        assert_eq!(b.next_deadline(), Some(at(1500)));
        assert!(b.on_event(at(1499), EMPTY).is_empty());
        assert_eq!(b.on_event(at(1500), BUSY), [RequestKeyframe]);
        assert_eq!(b.next_deadline(), Some(at(3000)));
        assert!(b.on_event(at(1600), VideoIdrSent).is_empty());
        assert_eq!(b.next_deadline(), Some(at(3600)));
    }
}

#[test]
fn a_late_channel_keeps_the_pending_reset_request() {
    let start = Instant::now();
    let mut b = ProfileBehavior::new(Default::default());
    b.on_event(start, VideoStream(true));
    b.on_event(start, VideoEncoder(Started));
    assert_eq!(
        b.on_event(start, VideoKeyframeDemand(EncoderStart)),
        [RequestKeyframe]
    );
    let reset = start + Duration::from_millis(100);
    b.on_event(reset, VideoEncoder(Reset));
    assert!(b
        .on_event(reset, VideoKeyframeDemand(EncoderReset))
        .is_empty());
    let due = b.next_deadline().unwrap();
    b.on_event(reset, ChannelId(Some("20772104".into())));
    assert_eq!(b.next_deadline(), Some(due));
    assert_eq!(b.on_event(due, BUSY), [RequestKeyframe]);
    assert_eq!(b.next_deadline(), Some(due + Duration::from_millis(1500)));
}

#[test]
fn closed_stream_ui_and_old_sources_do_not_schedule_phone_refreshes() {
    let now = Instant::now();
    let mut b = honda_video(now);
    b.on_event(now, VideoStream(false));
    b.on_event(now, VideoKeyframeDemand(EncoderStart));
    b.on_event(now, VideoIdrSent);
    assert_eq!(b.next_deadline(), None);
    assert_eq!(b.on_event(now, VideoStream(true)), [RequestKeyframe]);
    for stop in [
        VideoEncoder(Paused),
        VideoEncoder(Reset),
        VideoStream(false),
        ChannelId(None),
    ] {
        b.on_event(now, VideoEncoder(Started));
        b.on_event(now, VideoIdrSent);
        assert!(b.next_deadline().is_some());
        b.on_event(now, stop);
        assert_eq!(b.next_deadline(), None);
        b.on_event(now, VideoStream(true));
        assert_eq!(b.next_deadline(), None);
        assert!(b.on_event(now + Duration::from_secs(3), EMPTY).is_empty());
    }
}

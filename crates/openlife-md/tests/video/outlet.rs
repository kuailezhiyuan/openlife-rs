use super::*;
use std::time::Duration;
use tokio::time::advance;

const LIMITS: VideoQueueLimits = VideoQueueLimits {
    max_bytes: 256 * 1024,
    max_age: Duration::from_millis(250),
};

#[test]
fn byte_pressure_rejects_the_broken_chain_and_asks_once_until_the_next_idr() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let (video, mut asks) = outlet.take_video_with_requests().unwrap();
    video.set_limits(Some(LIMITS), 580_000);
    sink.video(vec![1; LIMITS.max_bytes - 1], true);
    assert_eq!(sink.submit_video(vec![2], false), VideoAdmission::Queued);
    assert_eq!(video.snapshot().queued_frames, 2);
    assert!(!asks.has_changed().unwrap());

    assert_eq!(sink.submit_video(vec![3], false), VideoAdmission::Dropped);
    assert!(video.try_recv().is_none());
    assert_eq!(*asks.borrow_and_update(), 1);
    assert!(video.take_keyframe_demand());
    assert_eq!(sink.submit_video(vec![4], false), VideoAdmission::Dropped);
    assert!(!asks.has_changed().unwrap());
    assert!(!video.take_keyframe_demand());

    assert_eq!(sink.submit_video(vec![5], true), VideoAdmission::Queued);
    assert_eq!(sink.submit_video(vec![6], false), VideoAdmission::Queued);
    assert_eq!(video.try_recv().unwrap().data, [5]);
    assert_eq!(video.try_recv().unwrap().data, [6]);
}

#[test]
fn a_lone_large_idr_survives_pressure_but_cannot_repair_its_lost_suffix() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let (video, asks) = outlet.take_video_with_requests().unwrap();
    video.set_limits(Some(LIMITS), 580_000);
    let large = vec![1; LIMITS.max_bytes + 1];
    assert_eq!(
        sink.submit_video(large.clone(), true),
        VideoAdmission::Queued
    );
    assert_eq!(sink.submit_video(vec![2], false), VideoAdmission::Dropped);
    assert_eq!(video.try_recv().unwrap().data, large);
    assert_eq!(video.confirm_idr(video.generation()), Some(false));
    assert!(video.take_keyframe_demand());
    assert_eq!(sink.submit_video(vec![3], false), VideoAdmission::Dropped);
    assert_eq!(*asks.borrow(), 1);
    sink.video(vec![4], true);
    assert_eq!(video.try_recv().unwrap().data, [4]);
    assert_eq!(video.confirm_idr(video.generation()), Some(true));
}

#[test]
fn a_new_idr_replaces_a_full_or_over_budget_chain_without_a_request() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let (video, asks) = outlet.take_video_with_requests().unwrap();
    video.set_limits(Some(LIMITS), 580_000);
    for (count, size) in [(BACKLOG, 1), (1, LIMITS.max_bytes), (1, 580_000)] {
        for n in 0..count {
            sink.video(vec![1], n == 0);
        }
        let fresh = vec![2; size];
        assert_eq!(
            sink.submit_video(fresh.clone(), true),
            VideoAdmission::Queued
        );
        assert_eq!(video.snapshot().queued_frames, 1);
        assert_eq!(video.try_recv().unwrap().data, fresh);
        assert!(!asks.has_changed().unwrap());
    }
}

#[tokio::test(start_paused = true)]
async fn an_in_flight_idr_cannot_cover_a_later_count_overflow() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let (video, asks) = outlet.take_video_with_requests().unwrap();
    video.set_limits(Some(LIMITS), 580_000);
    sink.video(vec![0], true);
    let (generation, _) = video.recv_tagged().await;
    for n in 1..=BACKLOG {
        assert_eq!(
            sink.submit_video(vec![n as u8], false),
            VideoAdmission::Queued
        );
    }
    assert_eq!(sink.submit_video(vec![9], false), VideoAdmission::Dropped);
    assert_eq!(video.snapshot().queued_frames, 0);
    assert!(asks.has_changed().unwrap());
    assert!(video.take_keyframe_demand());
    sink.video(vec![10], true);
    assert_eq!(video.confirm_idr(generation), Some(false));
    assert_eq!(video.recv().await.data, [10]);
    assert_eq!(video.confirm_idr(generation), Some(true));
}

#[tokio::test(start_paused = true)]
async fn only_pictures_older_than_the_age_limit_expire_with_their_dependents() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let (video, asks) = outlet.take_video_with_requests().unwrap();
    video.set_limits(Some(LIMITS), 580_000);
    sink.video(vec![1], true);
    sink.video(vec![2], false);
    advance(LIMITS.max_age).await;
    assert_eq!(video.try_recv().unwrap().data, [1]);
    sink.video(vec![3], false);
    advance(Duration::from_nanos(1)).await;
    let waiting = video.recv();
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_eq!(video.snapshot().queued_frames, 0);
    assert!(asks.has_changed().unwrap());
    assert_eq!(sink.submit_video(vec![4], false), VideoAdmission::Dropped);
    sink.video(vec![5], true);
    assert!(!video.take_keyframe_demand());
    assert_eq!(waiting.await.data, [5]);
}

#[tokio::test(start_paused = true)]
async fn a_fresh_idr_survives_an_expired_prefix_even_when_both_fit() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let (video, asks) = outlet.take_video_with_requests().unwrap();
    video.set_limits(Some(LIMITS), 580_000);
    sink.video(vec![1], true);
    advance(LIMITS.max_age + Duration::from_millis(1)).await;
    sink.video(vec![2], true);
    sink.video(vec![3], false);
    assert_eq!(video.try_recv().unwrap().data, [2]);
    assert_eq!(video.try_recv().unwrap().data, [3]);
    assert!(!asks.has_changed().unwrap());
}

#[tokio::test(start_paused = true)]
async fn limits_survive_a_source_change_but_not_a_reconnect() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let video = outlet.take_video().unwrap();
    video.set_limits(Some(LIMITS), 580_000);
    sink.stream(true);
    sink.video(vec![1], true);
    advance(Duration::from_secs(1)).await;
    assert!(video.try_recv().is_none());
    assert_eq!(sink.submit_video(vec![2], false), VideoAdmission::Dropped);
    outlet.return_video();

    let (generic, asks) = outlet.take_video_with_requests().unwrap();
    assert!(!generic.take_keyframe_demand());
    assert_eq!(
        sink.submit_video(vec![3; LIMITS.max_bytes], false),
        VideoAdmission::Queued
    );
    assert_eq!(sink.submit_video(vec![4], false), VideoAdmission::Queued);
    advance(Duration::from_secs(1)).await;
    assert_eq!(generic.try_recv().unwrap().data.len(), LIMITS.max_bytes);
    assert_eq!(generic.try_recv().unwrap().data, [4]);
    assert!(!asks.has_changed().unwrap());
}

#[test]
fn snapshots_count_waiting_pictures_without_consuming_them() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let video = outlet.take_video().expect("the video half");
    assert_eq!(video.snapshot().queued_frames, 0);

    assert_eq!(sink.submit_video(vec![1], true), VideoAdmission::Queued);
    let first = video.snapshot();
    assert_eq!(first.queued_frames, 1);
    assert_eq!(video.snapshot(), first);

    sink.video(vec![2], false);
    assert_eq!(video.snapshot().queued_frames, 2);
    let frame = video.try_recv().expect("first picture");
    assert_eq!(frame.data, vec![1]);
    assert!(frame.keyframe);
    assert_eq!(video.snapshot().queued_frames, 1);
    assert_eq!(video.try_recv().expect("second picture").data, vec![2]);
    assert_eq!(video.snapshot().queued_frames, 0);
}

#[test]
fn a_submission_delayed_across_reconnect_cannot_reach_the_next_reader() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let video = outlet.take_video().expect("first session");
    let session = video.session.load(Ordering::Relaxed);
    assert_eq!(sink.submit_video(vec![1], true), VideoAdmission::Queued);
    outlet.return_video();
    assert_eq!(sink.submit_video(vec![2], false), VideoAdmission::NoReader);

    let next = outlet.take_video().expect("next session");
    assert_eq!(next.snapshot().queued_frames, 0);
    // Resume a submission that sampled the previous session before locking.
    let late = Frame {
        data: vec![3],
        keyframe: false,
    };
    assert_eq!(video.push(session, late), VideoAdmission::NoReader);
    assert_eq!(next.snapshot().queued_frames, 0);
    assert_eq!(sink.submit_video(vec![4], true), VideoAdmission::Queued);
    assert_eq!(next.try_recv().expect("new picture").data, vec![4]);
}

#[test]
#[should_panic(expected = "video queue lock poisoned")]
fn a_poisoned_queue_cannot_report_successful_admission() {
    let outlet = Outlet::new();
    let video = outlet.take_video().expect("the video half");
    let poison = std::thread::spawn(move || {
        let _guard = video.waiting();
        panic!("poison the video queue");
    });
    poison.join().expect_err("the queue was poisoned");
    outlet.sink().submit_video(vec![1], true);
}

/// Queues are handed over one at a time and a session starts on an empty
/// one: what the last car left belongs to a car that is no longer there.
#[tokio::test]
async fn a_session_takes_its_queues_empty() {
    let outlet = Outlet::new();
    let sink = outlet.sink();

    let video = outlet.take_video().expect("the video half");
    assert!(outlet.take_video().is_none(), "one car, one owner");

    let waiting = video.recv();
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    let () = sink.video(vec![4], true);
    assert_eq!(waiting.await.data, vec![4]);

    sink.video(vec![5], false);
    outlet.return_video();
    let video = outlet.take_video().expect("given back");
    assert!(video.try_recv().is_none(), "the stale frame is gone");
}

/// A full queue gives up the oldest picture that is not a keyframe, because
/// what follows that picture can no longer be decoded — which is what the
/// request that goes with the drop is for.
#[tokio::test]
async fn a_full_queue_gives_up_the_oldest_picture_a_decoder_could_not_start_at() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let mut asks = outlet.keyframe_requests();
    let video = outlet.take_video().expect("the video half");

    // A keyframe and the seven pictures that fit beside it.
    sink.video(vec![0], true);
    for n in 1..BACKLOG as u8 {
        sink.video(vec![n], false);
    }
    // The one after them has no room: the oldest picture that is not a
    // keyframe goes, and the keyframe stays.
    assert_eq!(
        sink.submit_video(vec![BACKLOG as u8], false),
        VideoAdmission::Queued
    );
    assert_eq!(video.snapshot().queued_frames, 8);

    let mut waiting = Vec::new();
    while let Some(frame) = video.try_recv() {
        waiting.push(frame.data[0]);
    }
    assert_eq!(waiting, vec![0, 2, 3, 4, 5, 6, 7, 8]);
    asks.changed().await.expect("a keyframe was asked for");
}

/// The keyframe is the last picture to go: a queue holding nothing else
/// gives up its oldest one rather than the one behind it.
#[tokio::test]
async fn a_queue_of_nothing_but_keyframes_gives_up_the_oldest() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let video = outlet.take_video().expect("the video half");

    for n in 0..=BACKLOG as u8 {
        sink.video(vec![n], true);
    }
    assert_eq!(video.recv().await.data, vec![1]);
}

/// A picture nobody is reading is not queued, and is not counted as a drop:
/// a phone that started before its car did is the ordinary case now.
#[tokio::test]
async fn a_picture_no_session_is_reading_is_not_queued() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let asks = outlet.keyframe_requests();

    assert_eq!(sink.submit_video(vec![0], true), VideoAdmission::NoReader);
    // More than the queue holds: had they gone in, the oldest would have
    // been given up and a keyframe asked for.
    for n in 0..=BACKLOG as u8 {
        sink.video(vec![n], n == 0);
    }
    assert_eq!(outlet.video.snapshot().queued_frames, 0);
    assert!(
        !asks.has_changed().expect("outlet still open"),
        "nothing was dropped"
    );

    let video = outlet.take_video().expect("the video half");
    assert!(
        video.try_recv().is_none(),
        "nothing was kept for a car that was not there"
    );

    // A session reading it is a session it is kept for.
    sink.video(vec![9], true);
    assert_eq!(video.recv().await.data, vec![9]);
}

/// A drop is reported only once the car has started its encoder. A phone
/// streams while CarPlay is still preconnecting and the car has said
/// nothing, and the session throws those pictures away: a queue filling
/// against a car that is not reading is one line per frame for an ordinary
/// start, and says nothing anybody can act on.
#[test]
fn a_drop_is_reported_once_the_car_wants_pictures_and_not_before() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let _video = outlet.take_video().expect("the video half");
    // A queue's worth, and enough past it to cross the hundredth drop.
    let overflowing = || {
        for n in 0..BACKLOG as u64 + REPORT_EVERY {
            sink.video(vec![0], n == 0);
        }
    };

    let said = printed(overflowing);
    assert!(
        !said.contains("outlet_backlog_dropped"),
        "nothing was said for a car that had asked for no picture: {said:?}"
    );

    // The same stream once the car is reading: the drop is the queue
    // falling behind, and it starts counting at nothing, not at what was
    // thrown away before.
    outlet.encoding(true);
    let said = printed(overflowing);
    assert_eq!(
        said.matches("outlet_backlog_dropped").count(),
        1,
        "one line for a hundred drops: {said:?}"
    );
    assert!(
        said.contains("outlet_backlog_dropped channel=video dropped=100"),
        "{said:?}"
    );
}

/// The lines the queue prints while `what` runs, as the layer wrote them.
fn printed(what: impl FnOnce()) -> String {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let layer = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || Capture(sink.clone()))
        .finish();
    tracing::subscriber::with_default(layer, what);
    let lines = seen.lock().expect("capture lock poisoned").clone();
    String::from_utf8(lines).expect("UTF-8 trace output")
}

/// Where the layer writes: one buffer, read back once the lines are in it.
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("capture lock poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_stream_watch_says_what_the_sink_was_told() {
    let outlet = Outlet::new();
    let mut streaming = outlet.streaming();
    assert!(!*streaming.borrow());
    outlet.sink().stream(true);
    streaming.changed().await.expect("a change");
    assert!(*streaming.borrow());
}

#[test]
fn reconnect_does_not_inherit_a_drop_being_published() {
    use std::{sync::mpsc, thread};
    let outlet = Outlet::new();
    let (old, old_requests) = outlet.take_video_with_requests().unwrap();
    outlet.return_video();
    let (started, starting) = mpsc::channel();
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        // Pause the old producer after checking its generation and before
        // watch increments the version. A raw subscribe() could slip through.
        old.asks.send_modify(|count| {
            scope.spawn(|| {
                started.send(()).unwrap();
                sender
                    .send(outlet.take_video_with_requests().unwrap())
                    .unwrap();
            });
            starting.recv().unwrap();
            assert!(matches!(
                receiver.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            *count += 1;
        });
    });
    let (_, requests) = receiver.recv().unwrap();
    assert!(old_requests.has_changed().unwrap());
    assert!(!requests.has_changed().unwrap());
    let sink = outlet.sink();
    for _ in 0..=BACKLOG {
        sink.video(vec![1], false);
    }
    assert!(requests.has_changed().unwrap());
}

#[test]
fn queued_bytes_stays_in_sync_across_push_pop_evict_and_discard() {
    let outlet = Outlet::new();
    let video = outlet.take_video().unwrap();
    let sink = outlet.sink();

    let assert_consistent = |video: &Video| {
        let waiting = video.waiting();
        let sum: usize = waiting.frames.iter().map(|(f, _)| f.data.len()).sum();
        assert_eq!(waiting.queued_bytes, sum);
    };

    // Push beyond BACKLOG without limits to exercise oldest-delta eviction.
    for i in 0..(BACKLOG + 3) {
        let keyframe = i == 0;
        let len = 10 + i * 5;
        assert_eq!(
            sink.submit_video(vec![i as u8; len], keyframe),
            VideoAdmission::Queued
        );
        assert_consistent(&video);
    }

    // Pop one frame.
    assert!(video.try_recv().is_some());
    assert_consistent(&video);

    // Enable byte/age limits and trigger byte-pressure clear_chain + fresh IDR.
    video.set_limits(
        Some(VideoQueueLimits {
            max_bytes: 100,
            max_age: Duration::from_secs(5),
        }),
        usize::MAX,
    );
    assert_eq!(
        sink.submit_video(vec![9; 90], false),
        VideoAdmission::Dropped
    );
    assert_consistent(&video);

    assert_eq!(sink.submit_video(vec![7; 60], true), VideoAdmission::Queued);
    assert_consistent(&video);

    // Discard resets queued_bytes to 0.
    video.discard_pending();
    assert_eq!(video.waiting().queued_bytes, 0);
    assert_consistent(&video);
}

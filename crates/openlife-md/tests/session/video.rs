use super::transport::{confirm_info, gated_info, Gated};
use super::*;
use crate::{
    KeyframeReason::{EncoderReset, EncoderStart, QueueDrop, TransportBackpressure},
    SessionEvent::{VideoEncoder, VideoIdrSent, VideoKeyframeDemand, VideoStream},
    VideoEncoderState::{Paused, Reset, Started},
};
use futures_util::FutureExt;
use std::io;
use tokio::sync::mpsc;
use tokio::time::{advance, timeout};

#[derive(Default)]
struct Presses(Mutex<Vec<Command>>);

impl Input for Presses {
    fn press(&self, command: Command) -> futures_util::future::BoxFuture<'_, io::Result<()>> {
        self.0.lock().unwrap().push(command);
        Box::pin(async { Ok(()) })
    }
}

fn setup(delegate: &dyn Delegate) -> (Ports<'_>, Arc<Presses>) {
    let presses = Arc::new(Presses::default());
    let mut ports = ports(
        Arc::new(Outlet::new()),
        delegate,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    ports.input = presses.clone();
    (ports, presses)
}

struct Observe(mpsc::UnboundedSender<SessionEvent>);

impl SessionBehavior for Observe {
    fn on_event(&mut self, _: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
        if matches!(
            event,
            VideoEncoder(_) | VideoStream(_) | VideoIdrSent | VideoKeyframeDemand(_)
        ) {
            self.0.send(event).unwrap();
        }
        Vec::new()
    }
}

type DisconnectHook<'a> = Box<dyn Fn(&SessionHandle) + Send + Sync + 'a>;

#[derive(Default)]
struct Host<'a> {
    events: Mutex<Option<mpsc::UnboundedReceiver<SessionEvent>>>,
    handle: Mutex<Option<SessionHandle>>,
    on_disconnect: Option<DisconnectHook<'a>>,
}

impl Host<'_> {
    fn take(&self) -> (SessionHandle, mpsc::UnboundedReceiver<SessionEvent>) {
        (
            self.handle.lock().unwrap().take().unwrap(),
            self.events.lock().unwrap().take().unwrap(),
        )
    }
}

impl Delegate for Host<'_> {
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.events.lock().unwrap() = Some(rx);
        Box::new(Observe(tx))
    }

    fn connected(&self, session: SessionHandle) {
        *self.handle.lock().unwrap() = Some(session);
    }

    fn session(&self, up: bool) {
        if !up {
            if let Some(callback) = &self.on_disconnect {
                let (control, _) = self.take();
                callback(&control);
            }
        }
    }
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> crate::machine::ScreenOverride {
        Default::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        Default::default()
    }
}

async fn connect<T: Transport, F: std::future::Future>(
    ports: &Ports<'_>,
    transport: impl FnOnce(DuplexStream) -> T,
    drive: impl FnOnce(Car) -> F,
) -> F::Output {
    let (device, pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    timeout(Duration::from_secs(5), async {
        // Deliver the control before the peer runs, even before HU_INFO.
        let (result, output) = tokio::join!(biased;
            run_transport(transport(device), &settings, None, ports),
            drive(Car { pipe }),
        );
        result.expect("clean disconnect");
        output
    })
    .await
    .expect("video session made progress")
}

#[tokio::test(start_paused = true)]
async fn builtin_skips_a_closed_stream_and_throttles_from_the_first_press() {
    let watched = Watched::default();
    let (ports, presses) = setup(&watched);
    let sink = ports.outlet.sink();
    connect(&ports, Multiplexed, async |mut car| {
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        assert!(presses.0.lock().unwrap().is_empty());

        sink.stream(true);
        let first = Instant::now();
        car.start_the_encoder().await;
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame]);

        advance(Duration::from_millis(1999)).await;
        car.expect(VIDEO_HEARTBEAT).await;
        car.start_the_encoder().await;
        assert_eq!(first.elapsed(), Duration::from_millis(1999));
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame]);

        advance(Duration::from_millis(1)).await;
        car.start_the_encoder().await;
        assert_eq!(first.elapsed(), Duration::from_millis(2000));
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
    })
    .await;
}

async fn expect_start(events: &mut mpsc::UnboundedReceiver<SessionEvent>) {
    assert_eq!(events.recv().await, Some(VideoEncoder(Started)));
    assert_eq!(events.recv().await, Some(VideoKeyframeDemand(EncoderStart)));
}

fn assert_closed(session: &SessionHandle) {
    assert!(session.closed().now_or_never().is_some());
    assert!(matches!(
        session.try_send(HostCommand::Navigation(HostNavigation::SourceChanged)),
        Err(mpsc::error::TrySendError::Closed(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn behavior_observes_every_start_pause_reset_and_stream_change_independently() {
    let host = Host::default();
    let (ports, presses) = setup(&host);
    let sink = ports.outlet.sink();
    let handle = connect(&ports, Multiplexed, async |mut car| {
        let (handle, mut events) = host.take();
        assert_eq!(events.recv().await, Some(VideoStream(false)));
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        sink.stream(true);
        assert_eq!(events.recv().await, Some(VideoStream(true)));
        for (service, state) in [
            (HU_VIDEO_ENCODER_PAUSE, Paused),
            (HU_VIDEO_ENCODER_RESET, Reset),
        ] {
            car.start_the_encoder().await;
            expect_start(&mut events).await;
            car.send(service, &[]).await;
            assert_eq!(events.recv().await, Some(VideoEncoder(state)));
        }
        assert_eq!(events.recv().await, Some(VideoKeyframeDemand(EncoderReset)));
        sink.stream(false);
        assert_eq!(events.recv().await, Some(VideoStream(false)));
        drop(car);
        handle.closed().await;
        assert_eq!(events.recv().await, None);
        handle
    })
    .await;
    assert_closed(&handle);
    assert!(presses.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_queue_drop_reaches_the_behavior_without_an_implicit_keyframe_press() {
    let host = Host::default();
    let (ports, presses) = setup(&host);
    let sink = ports.outlet.sink();
    sink.stream(true);
    connect(&ports, Multiplexed, async |mut car| {
        let (_, mut events) = host.take();
        assert_eq!(events.recv().await, Some(VideoStream(true)));
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;

        // Fill all eight slots and displace a dependent picture without yielding.
        for n in 0..=8 {
            sink.video(vec![n], false);
        }
        assert_eq!(events.recv().await, Some(VideoKeyframeDemand(QueueDrop)));
        for n in 1..=8 {
            assert_eq!(car.expect(VIDEO_DATA).await.body, [n]);
        }
        assert!(events.is_empty());
    })
    .await;
    assert!(presses.0.lock().unwrap().is_empty());
}

/// Reject one whole picture at the transport boundary, before any USB bytes
/// reach the peer. All other traffic goes through the ordinary duplex pipe.
struct Busy(DuplexStream);

struct VideoWriter {
    inner: Multiplexed<tokio::io::WriteHalf<DuplexStream>>,
    rejected: bool,
}

impl Transport for Busy {
    type Rx = Multiplexed<tokio::io::ReadHalf<DuplexStream>>;
    type Tx = VideoWriter;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, inner) = Multiplexed(self.0).split();
        (
            rx,
            VideoWriter {
                inner,
                rejected: false,
            },
        )
    }
}

impl Sender for VideoWriter {
    async fn send(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        if !self.rejected && chunk.channel == frame::VIDEO {
            let message = frame::decode(chunk.channel, &chunk.body).unwrap();
            if message.service_type == VIDEO_DATA {
                self.rejected = true;
                return Err(io::ErrorKind::WouldBlock.into());
            }
        }
        self.inner.send(chunk).await
    }

    async fn send_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        self.send(chunk).await
    }
}

#[tokio::test(start_paused = true)]
async fn transport_backpressure_requests_a_keyframe_and_the_next_picture_passes() {
    let host = Host::default();
    let (ports, presses) = setup(&host);
    let sink = ports.outlet.sink();
    sink.stream(true);
    connect(&ports, Busy, async |mut car| {
        let (_, mut events) = host.take();
        assert_eq!(events.recv().await, Some(VideoStream(true)));
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        sink.video(vec![1], true);
        assert_eq!(
            events.recv().await,
            Some(VideoKeyframeDemand(TransportBackpressure))
        );
        sink.video(vec![2], false);
        assert_eq!(car.expect(VIDEO_DATA).await.body, [2]);
        assert!(events.is_empty());
        sink.video(vec![3], true);
        assert_eq!(car.expect(VIDEO_DATA).await.body, [3]);
        assert_eq!(events.recv().await, Some(VideoIdrSent));
        assert!(events.is_empty());
    })
    .await;
    assert!(presses.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn bounded_video_waits_for_a_new_idr_after_transport_loss() {
    struct Bounded;
    impl SessionBehavior for Bounded {
        fn video_profile(&self) -> crate::VideoProfile {
            crate::VideoProfile {
                queue: Some(crate::VideoQueueLimits {
                    max_bytes: 1024,
                    max_age: Duration::from_secs(1),
                }),
                ..Default::default()
            }
        }
    }
    let watched = Watched {
        behavior: Some(Box::new(|| Box::new(Bounded))),
        ..Default::default()
    };
    let (ports, _) = setup(&watched);
    let sink = ports.outlet.sink();
    connect(&ports, Busy, async |mut car| {
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        // Busy rejects the first picture. Its dependent must never reach the car.
        sink.video(vec![1], true);
        sink.video(vec![2], false);
        sink.video(vec![3], true);
        sink.video(vec![4], false);
        for n in [3, 4] {
            assert_eq!(car.expect(VIDEO_DATA).await.body, [n]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn disconnect_before_the_handshake_wakes_closed_and_isolates_the_next_queue() {
    let host = Host::default();
    let (ports, _presses) = setup(&host);
    let sink = ports.outlet.sink();
    let old = connect(&ports, Multiplexed, async |car| {
        let (video, _events) = host.take();
        assert!(video.closed().now_or_never().is_none());
        drop(car);
        video.closed().await;
        video
    })
    .await;
    assert_closed(&old);

    let current = connect(&ports, Multiplexed, async |mut car| {
        let (video, mut events) = host.take();
        assert_eq!(events.recv().await, Some(VideoStream(false)));
        car.handshake(asked()).await;
        sink.stream(true);
        assert_eq!(events.recv().await, Some(VideoStream(true)));
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        sink.video(vec![3], true);
        assert_closed(&old);
        assert_eq!(car.expect(VIDEO_DATA).await.body, [3]);
        assert_eq!(events.recv().await, Some(VideoIdrSent));
        video
    })
    .await;
    assert_closed(&current);
}

#[tokio::test(start_paused = true)]
async fn cancelling_before_the_handshake_closes_clones_and_releases_the_queue() {
    let host = Host::default();
    let (ports, _presses) = setup(&host);
    let settings = Machine::default();
    let (device, _peer) = tokio::io::duplex(65536);
    let mut session = Box::pin(run(device, &settings, None, &ports));
    assert!(futures_util::poll!(&mut session).is_pending());
    let (video, _events) = host.take();
    let clone = video.clone();
    let mut closed = Box::pin(clone.closed());
    assert!(futures_util::poll!(&mut closed).is_pending());
    drop(session);
    timeout(Duration::from_secs(1), closed).await.unwrap();
    assert_closed(&video);
    assert_closed(&clone);
    assert!(ports.outlet.take_video().is_some());
    ports.outlet.return_video();
}

#[tokio::test(start_paused = true)]
async fn a_session_without_the_video_queue_keeps_heartbeats_but_skips_demands() {
    let host = Host::default();
    let (mut ports, presses) = setup(&host);
    ports.outlet = quiet();
    ports.outlet.sink().stream(true);
    connect(&ports, Multiplexed, async |mut car| {
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        car.expect(VIDEO_HEARTBEAT).await;
    })
    .await;
    let (handle, mut events) = host.take();
    assert_closed(&handle);
    assert_eq!(events.recv().await, Some(VideoStream(true)));
    assert_eq!(events.recv().await, Some(VideoEncoder(Started)));
    assert_eq!(events.recv().await, None);
    assert!(presses.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn disconnect_callback_cannot_enqueue_into_a_retired_session() {
    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();
    let admission = Mutex::new(None);
    let host = Host {
        on_disconnect: Some(Box::new(|control| {
            assert_closed(control);
            *admission.lock().unwrap() = Some(sink.submit_video(vec![1], true));
        })),
        ..Default::default()
    };
    let (mut ports, _) = setup(&host);
    ports.outlet = outlet;
    connect(&ports, Multiplexed, async |mut car| {
        car.handshake(asked()).await;
        car.start_the_encoder().await;
    })
    .await;
    assert_eq!(
        *admission.lock().unwrap(),
        Some(crate::VideoAdmission::NoReader)
    );
}

#[tokio::test(start_paused = true)]
async fn immediate_reconnect_owns_every_feed_before_old_drop_returns() {
    let next = Host::default();
    let (next_ports, _) = setup(&next);
    let outlet = &next_ports.outlet;
    let settings = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let reconnect = Mutex::new(Box::pin(run(device, &settings, None, &next_ports)));
    {
        let first = Host {
            on_disconnect: Some(Box::new(|control| {
                assert_closed(control);
                // Poll the replacement once, without waiting inside the callback.
                // Its receivers must survive the rest of the old session's Drop.
                assert!(reconnect.lock().unwrap().as_mut().now_or_never().is_none());
            })),
            ..Default::default()
        };
        let (mut ports, _) = setup(&first);
        ports.outlet = outlet.clone();
        connect(&ports, Multiplexed, async |mut car| {
            car.handshake(asked()).await;
            car.start_the_encoder().await;
        })
        .await;
    }
    let (control, mut events) = next.take();
    assert_eq!(events.recv().await, Some(VideoStream(false)));
    assert!(outlet.take_video().is_none());
    assert!(outlet.take_media().is_none());
    assert!(outlet.take_navi().is_none());
    assert!(outlet.take_playing().is_none());
    let peer = async move {
        let mut car = Car { pipe };
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        assert_eq!(
            outlet.sink().submit_video(vec![2], true),
            crate::VideoAdmission::Queued
        );
        assert_eq!(car.expect(VIDEO_DATA).await.body, [2]);
        assert_eq!(events.recv().await, Some(VideoIdrSent));
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(reconnect.into_inner().unwrap(), peer)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_closed(&control);
}

struct SampleQueue {
    deadline: Option<std::time::Instant>,
    events: mpsc::UnboundedSender<SessionEvent>,
}

impl SessionBehavior for SampleQueue {
    fn on_event(&mut self, now: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
        match event {
            VideoEncoder(Started) => self.deadline = Some(now + Duration::from_millis(100)),
            SessionEvent::Tick { .. } => {
                self.deadline = None;
                self.events.send(event).unwrap();
            }
            VideoIdrSent => self.events.send(event).unwrap(),
            _ => {}
        }
        Vec::new()
    }

    fn next_deadline(&self) -> Option<std::time::Instant> {
        self.deadline
    }
}

#[tokio::test(start_paused = true)]
async fn pending_idr_keeps_commands_live_and_tick_samples_pictures_waiting_behind_it() {
    let (tx, mut events) = mpsc::unbounded_channel();
    let watched = Watched {
        behavior: Some(Box::new(move || {
            Box::new(SampleQueue {
                deadline: None,
                events: tx.clone(),
            })
        })),
        ..Default::default()
    };
    let (ports, _) = setup(&watched);
    let sink = ports.outlet.sink();
    let (tx, mut gates) = mpsc::channel(1);
    connect(
        &ports,
        |pipe| Gated(pipe, tx),
        async |mut car| {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            car.start_the_encoder().await;
            sink.video(vec![1], true);
            assert_eq!(car.expect(VIDEO_DATA).await.body, [1]);
            sink.video(vec![2], false);
            car.ask(&[0]).await;
            assert_eq!(
                events.recv().await,
                Some(SessionEvent::Tick {
                    video_queue_empty: false
                })
            );
            assert!(events.is_empty());
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            assert_eq!(events.recv().await, Some(VideoIdrSent));
            assert_eq!(car.expect(VIDEO_DATA).await.body, [2]);
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn only_an_idr_from_the_latest_encoder_start_notifies_the_behavior() {
    for transition in [
        Some((HU_VIDEO_ENCODER_PAUSE, Paused, false)),
        Some((HU_VIDEO_ENCODER_PAUSE, Paused, true)),
        Some((HU_VIDEO_ENCODER_RESET, Reset, false)),
        Some((HU_VIDEO_ENCODER_RESET, Reset, true)),
        None, // A repeated START also requests a fresh keyframe.
    ] {
        let host = Host::default();
        let (ports, _) = setup(&host);
        let sink = ports.outlet.sink();
        let (tx, mut gates) = mpsc::channel(1);
        connect(
            &ports,
            |pipe| Gated(pipe, tx),
            async |mut car| {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                let (_, mut events) = host.take();
                assert_eq!(events.recv().await, Some(VideoStream(false)));
                car.start_the_encoder().await;
                expect_start(&mut events).await;
                sink.video(vec![1], true);
                assert_eq!(car.expect(VIDEO_DATA).await.body, [1]);
                let old = gates.recv().await.unwrap();
                sink.video(vec![99], true);

                if let Some((service, state, restart)) = transition {
                    car.send(service, &[]).await;
                    assert_eq!(events.recv().await, Some(VideoEncoder(state)));
                    if !restart {
                        old.send(Ok(())).unwrap();
                        assert!(timeout(Duration::from_millis(10), events.recv())
                            .await
                            .is_err());
                        return;
                    }
                }
                car.start_the_encoder().await;
                expect_start(&mut events).await;
                old.send(Ok(())).unwrap();
                sink.video(vec![2], true);
                assert_eq!(car.expect(VIDEO_DATA).await.body, [2]);
                assert!(events.is_empty(), "stale IDR after {transition:?}");
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                assert_eq!(events.recv().await, Some(VideoIdrSent));
                assert!(events.is_empty());
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn unrelated_prompt_and_keyframe_do_not_wait_for_a_host_module_write() {
    let watched = Watched::default();
    let (ports, presses) = setup(&watched);
    let sink = ports.outlet.sink();
    sink.stream(true);
    let (tx, mut gates) = mpsc::channel(1);
    connect(
        &ports,
        |pipe| Gated(pipe, tx),
        async |mut car| {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            watched
                .handle()
                .try_send(HostCommand::Navigation(
                    crate::HostNavigation::RouteStarted(crate::RouteId(1)),
                ))
                .unwrap();
            car.expect(MODULE_STATUS).await;
            let pending = gates.recv().await.unwrap();
            car.start_the_encoder().await;
            assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame]);
            sink.navi(Navi::Pcm {
                timestamp_ms: 0,
                data: vec![1, 2],
            });
            car.expect(NAVI_TTS_INIT).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(NAVI_TTS_DATA).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            pending.send(Ok(())).unwrap();
        },
    )
    .await;
}

async fn reset(car: &mut Car) {
    car.send(HU_VIDEO_ENCODER_RESET, &[]).await;
    car.send(HU_GO_TO_FOREGROUND, &[]).await;
    car.expect(GO_TO_FOREGROUND_RESPONSE).await;
}

#[tokio::test(start_paused = true)]
async fn reset_without_start_recovers_once_at_the_end_of_the_default_cooldown() {
    let watched = Watched::default();
    let (ports, presses) = setup(&watched);
    let sink = ports.outlet.sink();
    sink.stream(true);
    connect(&ports, Multiplexed, async |mut car| {
        car.introduce_as("20062100", 2).await;
        car.send(HU_VIDEO_ENCODER_INIT, &proto::video_encoder_info(asked()))
            .await;
        car.expect(VIDEO_ENCODER_INIT_DONE).await;
        car.expect(FOREGROUND).await;
        car.start_the_encoder().await;
        reset(&mut car).await;
        reset(&mut car).await;
        assert_eq!(ports.report.json(serde_json::Value::Null)["encoding"], true);
        sink.video(vec![1], false);
        sink.navi(Navi::Pcm {
            timestamp_ms: 0,
            data: vec![1, 2],
        });
        car.expect(NAVI_TTS_INIT).await;
        car.expect(NAVI_TTS_DATA).await;
        car.expect(VIDEO_HEARTBEAT).await;
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame]);
        car.expect(NAVI_TTS_END).await;
        car.expect(VIDEO_HEARTBEAT).await;
        car.expect_silence(Duration::from_millis(1)).await;
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
        sink.video(vec![2], false);
        sink.video(vec![3], true);
        sink.video(vec![4], false);
        for n in [3, 4] {
            assert_eq!(car.expect(VIDEO_DATA).await.body, [n]);
        }
        advance(Duration::from_secs(2)).await;
        car.expect(VIDEO_HEARTBEAT).await;
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn reset_never_starts_a_stopped_unnegotiated_or_legacy_encoder() {
    for (major, init, start, pause) in [
        (2, false, false, false),
        (2, false, true, false),
        (2, true, false, false),
        (2, true, true, true),
        (1, true, true, false),
    ] {
        let watched = Watched::default();
        let (ports, presses) = setup(&watched);
        let sink = ports.outlet.sink();
        sink.stream(true);
        connect(&ports, Multiplexed, async |mut car| {
            car.introduce_as("20062100", major).await;
            if init {
                car.send(HU_VIDEO_ENCODER_INIT, &proto::video_encoder_info(asked()))
                    .await;
                car.expect(VIDEO_ENCODER_INIT_DONE).await;
                car.expect(FOREGROUND).await;
            }
            if start {
                car.start_the_encoder().await;
            }
            if pause {
                car.send(HU_VIDEO_ENCODER_PAUSE, &[]).await;
            }
            reset(&mut car).await;
            assert_eq!(
                ports.report.json(serde_json::Value::Null)["encoding"],
                false
            );
            for n in 0..=8 {
                sink.video(vec![n], n == 0);
            }
            car.expect_silence(Duration::from_millis(2100)).await;
            assert_eq!(presses.0.lock().unwrap().len(), usize::from(start));
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_rejected_recovery_idr_keeps_dependent_frames_blocked() {
    for from_reset in [true, false] {
        let watched = Watched::default();
        let (ports, _) = setup(&watched);
        let sink = ports.outlet.sink();
        sink.stream(true);
        connect(&ports, Busy, async |mut car| {
            car.handshake(asked()).await;
            car.start_the_encoder().await;
            if from_reset {
                reset(&mut car).await;
            } else {
                sink.video(vec![0; frame::max_body(frame::VIDEO) as usize + 1], false);
            }
            sink.video(vec![1], true);
            sink.video(vec![2], false);
            sink.video(vec![3], true);
            sink.video(vec![4], false);
            for n in [3, 4] {
                assert_eq!(car.expect(VIDEO_DATA).await.body, [n]);
            }
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn reset_invalidates_both_the_in_flight_idr_and_its_queued_successor() {
    let watched = Watched::default();
    let (ports, presses) = setup(&watched);
    let sink = ports.outlet.sink();
    sink.stream(true);
    let (tx, mut gates) = mpsc::channel(1);
    connect(
        &ports,
        |pipe| Gated(pipe, tx),
        async |mut car| {
            car.greet(3).await;
            confirm_info(&mut car, gates.recv().await.unwrap()).await;
            car.send(HU_VIDEO_ENCODER_INIT, &proto::video_encoder_info(asked()))
                .await;
            car.expect(VIDEO_ENCODER_INIT_DONE).await;
            car.expect(FOREGROUND).await;
            car.start_the_encoder().await;
            sink.video(vec![1], true);
            assert_eq!(car.expect(VIDEO_DATA).await.body, [1]);
            let old = gates.recv().await.unwrap();
            sink.video(vec![2], true);
            reset(&mut car).await;
            old.send(Ok(())).unwrap();
            sink.video(vec![3], false);
            advance(Duration::from_secs(2)).await;
            car.expect(VIDEO_HEARTBEAT).await;
            car.expect_silence(Duration::from_millis(1)).await;
            assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
            sink.video(vec![4], true);
            assert_eq!(car.expect(VIDEO_DATA).await.body, [4]);
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            sink.video(vec![5], false);
            assert_eq!(car.expect(VIDEO_DATA).await.body, [5]);
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn switching_streams_retires_queued_and_unconfirmed_idrs_even_if_watch_coalesces() {
    for initially_open in [false, true] {
        let host = Host::default();
        let (ports, _) = setup(&host);
        let sink = ports.outlet.sink();
        sink.stream(initially_open);
        let (tx, mut gates) = mpsc::channel(1);
        connect(
            &ports,
            |pipe| Gated(pipe, tx),
            async |mut car| {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                let (_, mut events) = host.take();
                assert_eq!(events.recv().await, Some(VideoStream(initially_open)));
                car.start_the_encoder().await;
                expect_start(&mut events).await;
                sink.video(vec![1], true);
                assert_eq!(car.expect(VIDEO_DATA).await.body, [1]);
                let old = gates.recv().await.unwrap();
                for n in 0..=8 {
                    sink.video(vec![n], false);
                }
                sink.stream(false);
                sink.stream(true);
                sink.video(vec![3], true);
                old.send(Ok(())).unwrap();
                assert_eq!(events.recv().await, Some(VideoStream(true)));
                assert_eq!(car.expect(VIDEO_DATA).await.body, [3]);
                assert!(events.is_empty());
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                assert_eq!(events.recv().await, Some(VideoIdrSent));
            },
        )
        .await;
    }
}

fn recovering() -> StandardBehavior {
    let mut standard = StandardBehavior::default();
    standard.set_video_recovery(Some(crate::VideoRecovery {
        refresh_after: Duration::from_secs(2),
        retry_interval: Duration::from_millis(1500),
    }));
    standard
}

#[tokio::test(start_paused = true)]
async fn an_older_idr_confirmation_cannot_cancel_a_later_queue_drop() {
    let watched = Watched {
        behavior: Some(Box::new(|| Box::new(recovering()))),
        ..Default::default()
    };
    let (ports, presses) = setup(&watched);
    let sink = ports.outlet.sink();
    sink.stream(true);
    let (tx, mut gates) = mpsc::channel(1);
    connect(
        &ports,
        |pipe| Gated(pipe, tx),
        async |mut car| {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            car.start_the_encoder().await;
            sink.video(vec![0], true);
            car.expect(VIDEO_DATA).await;
            let old = gates.recv().await.unwrap();
            // Both the in-flight IDR and the queued IDR precede the lost P frame.
            sink.video(vec![1], true);
            for n in 2..=9 {
                sink.video(vec![n], false);
            }
            // Process the drop while the write is still pending.
            car.expect_silence(Duration::from_millis(100)).await;
            old.send(Ok(())).unwrap();
            assert_eq!(car.expect(VIDEO_DATA).await.body, [1]);
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            for n in 3..=9 {
                assert_eq!(car.expect(VIDEO_DATA).await.body, [n]);
            }
            car.expect_silence(Duration::from_millis(1401)).await;
            assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
            sink.video(vec![10], true);
            car.expect(VIDEO_DATA).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            sink.video(vec![11], false);
            assert_eq!(car.expect(VIDEO_DATA).await.body, [11]);
            advance(Duration::from_millis(1600)).await;
            car.expect(VIDEO_HEARTBEAT).await;
            car.expect_silence(Duration::from_millis(1)).await;
            assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_shared_tick_requests_video_before_the_pending_navigation_write_completes() {
    struct SharedTick(StandardBehavior);

    impl SessionBehavior for SharedTick {
        fn subscriptions(&self) -> crate::Subscriptions {
            crate::Subscriptions {
                navigation: true,
                media: false,
            }
        }
        fn next_deadline(&self) -> Option<std::time::Instant> {
            self.0.next_deadline()
        }
        fn on_event(&mut self, now: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
            let tick = matches!(event, SessionEvent::Tick { .. });
            let mut actions = self.0.on_event(now, event);
            if tick {
                actions.extend(self.0.on_event(
                    now,
                    SessionEvent::Host(HostNavigation::TurnHidden(RouteId(1))),
                ));
            }
            actions
        }
    }

    for pause in [true, false] {
        let watched = Watched {
            behavior: Some(Box::new(|| Box::new(SharedTick(recovering())))),
            ..Default::default()
        };
        let (ports, presses) = setup(&watched);
        let sink = ports.outlet.sink();
        sink.stream(true);
        let (tx, mut gates) = mpsc::channel(1);
        connect(
            &ports,
            |pipe| Gated(pipe, tx),
            async |mut car| {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[0])).await;
                car.start_the_encoder().await;
                watched
                    .handle()
                    .try_send(HostCommand::Navigation(HostNavigation::RouteStarted(
                        RouteId(1),
                    )))
                    .unwrap();
                car.expect(MODULE_STATUS).await;
                let pending = gates.recv().await.unwrap();
                car.expect(VIDEO_HEARTBEAT).await;
                car.expect_silence(Duration::from_millis(501)).await;
                assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
                if pause {
                    car.send(HU_VIDEO_ENCODER_PAUSE, &[]).await;
                } else {
                    sink.stream(false);
                }
                car.ask(&[0]).await;
                pending.send(Ok(())).unwrap();
                car.expect(NEXT_TURN).await;
                advance(Duration::from_millis(1600)).await;
                if !pause {
                    car.expect(VIDEO_HEARTBEAT).await;
                }
                car.expect_silence(Duration::from_millis(1)).await;
                assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn idr_confirmation_stops_retries_and_starts_the_refresh_clock() {
    let watched = Watched {
        behavior: Some(Box::new(|| Box::new(recovering()))),
        ..Default::default()
    };
    let (ports, presses) = setup(&watched);
    let sink = ports.outlet.sink();
    sink.stream(true);
    let (tx, mut gates) = mpsc::channel(1);
    connect(
        &ports,
        |pipe| Gated(pipe, tx),
        async |mut car| {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            car.start_the_encoder().await;
            sink.video(vec![1], true);
            car.expect(VIDEO_DATA).await;
            let idr = gates.recv().await.unwrap();
            sink.video(vec![2], false);
            car.expect(VIDEO_HEARTBEAT).await;
            car.expect_silence(Duration::from_millis(600)).await;
            assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
            let confirmed = Instant::now();
            idr.send(Ok(())).unwrap();
            assert_eq!(car.expect(VIDEO_DATA).await.body, [2]);
            car.expect(VIDEO_HEARTBEAT).await;
            car.expect_silence(Duration::from_millis(599)).await;
            assert_eq!(confirmed.elapsed(), Duration::from_millis(1999));
            assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 2]);
            car.expect_silence(Duration::from_millis(2)).await;
            assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame; 3]);
        },
    )
    .await;
}

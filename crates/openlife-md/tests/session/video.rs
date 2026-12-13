use super::*;
use crate::{
    KeyframeHandling,
    KeyframeReason::{EncoderStart, QueueDrop, TransportBackpressure},
    VideoControl, VideoEvent,
    VideoEvent::{KeyframeRequested, Paused, Reset, Started},
    VideoState,
};
use futures_util::FutureExt;
use std::io;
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

type Scheduler = (VideoControl, mpsc::UnboundedReceiver<VideoEvent>);

type DisconnectHook<'a> = Box<dyn Fn(&VideoControl) + Send + Sync + 'a>;

#[derive(Default)]
struct Host<'a> {
    scheduler: Mutex<Option<Scheduler>>,
    on_disconnect: Option<DisconnectHook<'a>>,
}

impl Host<'_> {
    fn take(&self) -> Scheduler {
        self.scheduler
            .lock()
            .unwrap()
            .take()
            .expect("video queue acquired")
    }
}

impl Delegate for Host<'_> {
    fn video(&self, control: VideoControl) -> KeyframeHandling {
        let (tx, rx) = mpsc::unbounded_channel();
        assert!(self
            .scheduler
            .lock()
            .unwrap()
            .replace((control, rx))
            .is_none());
        KeyframeHandling::External(tx)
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

async fn expect_start(events: &mut mpsc::UnboundedReceiver<VideoEvent>) {
    assert_eq!(events.recv().await, Some(Started));
    assert_eq!(events.recv().await, Some(KeyframeRequested(EncoderStart)));
}

fn assert_closed(video: &VideoControl) {
    assert!(video.closed().now_or_never().is_some());
    assert_eq!(video.state(), VideoState::default());
    assert_eq!(video.queue_snapshot(), None);
}

#[tokio::test(start_paused = true)]
async fn external_gets_every_start_and_tracks_pause_reset_and_stream_independently() {
    let host = Host::default();
    let (ports, presses) = setup(&host);
    let sink = ports.outlet.sink();
    let video = connect(&ports, Multiplexed, async |mut car| {
        let (video, mut events) = host.take();
        assert_eq!(video.state(), VideoState::default());
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        assert!(video.state().encoding);
        assert!(!video.state().stream_open);

        sink.stream(true);
        for (service, event) in [
            (HU_VIDEO_ENCODER_PAUSE, Paused),
            (HU_VIDEO_ENCODER_RESET, Reset),
        ] {
            car.start_the_encoder().await;
            expect_start(&mut events).await;
            assert!(video.state().encoding);
            assert!(video.state().stream_open);
            car.send(service, &[]).await;
            assert_eq!(events.recv().await, Some(event));
            assert!(!video.state().encoding);
            assert!(video.state().stream_open);
        }
        sink.stream(false);
        assert_eq!(video.state(), VideoState::default());
        drop(car);
        video.closed().await;
        assert_eq!(events.recv().await, None);
        video
    })
    .await;
    assert_closed(&video);
    assert!(presses.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_queue_drop_reaches_only_the_external_scheduler() {
    let host = Host::default();
    let (ports, presses) = setup(&host);
    let sink = ports.outlet.sink();
    sink.stream(true);
    connect(&ports, Multiplexed, async |mut car| {
        let (video, mut events) = host.take();
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;

        // Fill all eight slots and displace a dependent picture without yielding.
        for n in 0..=8 {
            sink.video(vec![n], false);
        }
        assert_eq!(video.queue_snapshot().unwrap().queued_frames, 8);
        assert_eq!(events.recv().await, Some(KeyframeRequested(QueueDrop)));
        for n in 1..=8 {
            assert_eq!(car.expect(VIDEO_DATA).await.body, [n]);
        }
        assert_eq!(video.queue_snapshot().unwrap().queued_frames, 0);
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
}

#[tokio::test(start_paused = true)]
async fn transport_backpressure_requests_a_keyframe_and_the_next_picture_passes() {
    let host = Host::default();
    let (ports, presses) = setup(&host);
    let sink = ports.outlet.sink();
    sink.stream(true);
    connect(&ports, Busy, async |mut car| {
        let (_video, mut events) = host.take();
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        sink.video(vec![1], false);
        assert_eq!(
            events.recv().await,
            Some(KeyframeRequested(TransportBackpressure))
        );
        sink.video(vec![2], true);
        assert_eq!(car.expect(VIDEO_DATA).await.body, [2]);
        assert!(events.is_empty());
    })
    .await;
    assert!(presses.0.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn losing_the_external_receiver_uses_builtin_for_that_same_start() {
    let host = Host::default();
    let (ports, presses) = setup(&host);
    ports.outlet.sink().stream(true);
    connect(&ports, Multiplexed, async |mut car| {
        let (video, mut events) = host.take();
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        assert!(presses.0.lock().unwrap().is_empty());

        drop(events);
        car.start_the_encoder().await;
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame]);
        assert!(video.state().encoding);
        car.start_the_encoder().await;
        assert_eq!(*presses.0.lock().unwrap(), [Command::KeyFrame]);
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
        assert_eq!(video.queue_snapshot().unwrap().queued_frames, 0);
        drop(car);
        video.closed().await;
        video
    })
    .await;
    assert_closed(&old);

    let current = connect(&ports, Multiplexed, async |mut car| {
        let (video, mut events) = host.take();
        assert_eq!(video.queue_snapshot().unwrap().queued_frames, 0);
        car.handshake(asked()).await;
        sink.stream(true);
        car.start_the_encoder().await;
        expect_start(&mut events).await;
        sink.video(vec![3], true);
        assert_eq!(video.queue_snapshot().unwrap().queued_frames, 1);
        assert!(video.state().encoding && video.state().stream_open);
        assert_closed(&old);
        assert_eq!(car.expect(VIDEO_DATA).await.body, [3]);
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
async fn a_session_without_the_video_queue_never_offers_a_control() {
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
    assert!(host.scheduler.lock().unwrap().is_none());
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
    assert!(outlet.take_video().is_none());
    assert!(outlet.take_media().is_none());
    assert!(outlet.take_navi().is_none());
    assert!(outlet.take_voice().is_none());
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
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(reconnect.into_inner().unwrap(), peer)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_closed(&control);
}

#[tokio::test]
async fn closed_wakes_after_all_feeds_are_reusable_even_on_cancellation() {
    use std::task::{Context, Wake, Waker};

    struct OnClose {
        closed: Mutex<futures_util::future::BoxFuture<'static, ()>>,
        outlet: Arc<Outlet>,
        checked: std::sync::atomic::AtomicBool,
    }

    impl Wake for OnClose {
        fn wake(self: Arc<Self>) {
            // Check at the wake itself, before dropping the session can finish.
            let waker = Waker::from(self.clone());
            let mut closed = self.closed.lock().unwrap();
            if closed
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_ready()
            {
                let outlet = &self.outlet;
                let _video = outlet.take_video().expect("video returned before closed");
                outlet.return_media(outlet.take_media().unwrap());
                outlet.return_navi(outlet.take_navi().unwrap());
                outlet.return_voice(outlet.take_voice().unwrap());
                outlet.return_playing(outlet.take_playing().unwrap());
                outlet.return_video();
                self.checked
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    let host = Host::default();
    let (ports, _) = setup(&host);
    let settings = Machine::default();
    let (device, _peer) = tokio::io::duplex(65536);
    let mut session = Box::pin(run(device, &settings, None, &ports));
    assert!(futures_util::poll!(&mut session).is_pending());
    let (control, _events) = host.take();
    let check = Arc::new(OnClose {
        closed: Mutex::new(async move { control.closed().await }.boxed()),
        outlet: ports.outlet.clone(),
        checked: Default::default(),
    });
    // Register the waiter. Intermediate state changes can wake it before EOF.
    check.clone().wake();
    assert!(!check.checked.load(std::sync::atomic::Ordering::Relaxed));
    drop(session);
    assert!(check.checked.load(std::sync::atomic::Ordering::Relaxed));
}

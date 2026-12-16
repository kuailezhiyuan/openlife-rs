use super::*;
use crate::{
    link::Subscriptions,
    subscription::{MEDIA, TURN_BY_TURN},
    CallCommand,
    HostCommand::{Call, Navigation},
    HostNavigation::*,
    NextTurn,
    SessionEvent::{Host as FromHost, Ready, TbtSubscription},
    TurnDetail,
};
use futures_util::FutureExt;
use tokio::sync::mpsc::error::TrySendError;

const ROUTE: RouteId = RouteId(7);

#[derive(Default)]
pub(super) struct Subscribed {
    standard: StandardBehavior,
    media: bool,
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl Subscribed {
    pub(super) fn with_media() -> Self {
        Self {
            media: true,
            ..Default::default()
        }
    }
}

impl SessionBehavior for Subscribed {
    fn subscriptions(&self) -> Subscriptions {
        Subscriptions {
            navigation: true,
            media: self.media,
        }
    }

    fn on_event(&mut self, now: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
        if matches!(
            event,
            Ready | TbtSubscription(_) | FromHost(RouteStarted(_) | RouteEnded(_))
        ) {
            self.events.lock().unwrap().push(event.clone());
        }
        self.standard.on_event(now, event)
    }
}

#[derive(Default)]
struct Host {
    outlet: Arc<Outlet>,
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl Host {
    async fn connect<F: std::future::Future>(
        &self,
        capacity: usize,
        drive: impl FnOnce(Car, SessionHandle) -> F,
    ) -> F::Output {
        let events = self.events.clone();
        let watched = Watched {
            behavior: Some(Box::new(move || {
                Box::new(Subscribed {
                    events: events.clone(),
                    ..Default::default()
                })
            })),
            ..Default::default()
        };
        let (device, pipe) = tokio::io::duplex(capacity);
        let ports = ports(
            self.outlet.clone(),
            &watched,
            home(),
            Arc::new(Report::new()),
            no_location(),
        );
        let settings = Machine::default();
        let peer = async { drive(Car { pipe }, watched.handle()).await };
        tokio::time::timeout(Duration::from_secs(3), async {
            let (result, output) = tokio::join!(biased; run(device, &settings, None, &ports), peer);
            result.expect("clean disconnect");
            output
        })
        .await
        .expect("navigation session made progress")
    }
}

fn turn(remaining_distance: i32) -> NextTurn {
    NextTurn {
        action: 1,
        next_turn: 7,
        road_name: "Lake Road".into(),
        total_distance: 500,
        remaining_distance,
        detail: TurnDetail::TimeSeconds(12),
    }
}

fn change(distance: i32) -> HostCommand {
    Navigation(TurnChanged(ROUTE, turn(distance)))
}

async fn start(car: &mut Car) {
    car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[TURN_BY_TURN]))
        .await;
    car.ask(&[TURN_BY_TURN]).await;
}

async fn module(car: &mut Car, state: i32) {
    assert_eq!(
        car.expect(MODULE_STATUS).await.body,
        proto::module_status(proto::NAVI_MODULE, state)
    );
}

#[tokio::test(start_paused = true)]
async fn ready_waits_for_the_whole_initial_report_and_releases_queued_commands_in_order() {
    let host = &Host::default();
    host.connect(frame::OUTER_HEAD, |mut car, session| async move {
        session.try_send(Navigation(RouteStarted(ROUTE))).unwrap();
        session
            .try_send(Call(CallCommand::Start {
                muted: false,
                microphone: false,
            }))
            .unwrap();
        car.greet(2).await;
        tokio::time::advance(Duration::from_millis(500)).await;
        // Only the outer header fits. The initial report is still blocked.
        assert!(host.events.lock().unwrap().is_empty());
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 0), (6, 0), (8, 0), (9, 0)])
        );
        module(&mut car, proto::NAVI_RUNNING).await;
        car.expect(NAVI_TTS_INIT).await;
        assert_eq!(
            *host.events.lock().unwrap(),
            [Ready, FromHost(RouteStarted(ROUTE))]
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn only_valid_turn_start_and_stop_notify_behavior_even_on_repeats() {
    let host = Host::default();
    host.connect(65536, |mut car, session| async move {
        car.introduce("20062100").await;
        let mut malformed = module_list(&[TURN_BY_TURN]);
        malformed[1] = 2;
        car.send(HU_DATA_SUBSCRIBE_START, &malformed).await;
        car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
            .await;
        assert_eq!(
            car.ask(&[TURN_BY_TURN]).await.body,
            proto::data_subscribe_done(&[(TURN_BY_TURN, true)])
        );
        session.send(change(90)).await.unwrap();
        car.expect_silence(Duration::from_millis(10)).await;
        start(&mut car).await;
        start(&mut car).await;
        session.send(change(80)).await.unwrap();
        assert_eq!(car.expect(NEXT_TURN).await.body, turn(80).encode());
        for _ in 0..2 {
            car.send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[TURN_BY_TURN]))
                .await;
            car.ask(&[TURN_BY_TURN]).await;
        }
        session.send(change(70)).await.unwrap();
        session.send(Navigation(RouteEnded(ROUTE))).await.unwrap();
        module(&mut car, proto::NAVI_IDLE).await;
    })
    .await;
    assert_eq!(
        *host.events.lock().unwrap(),
        [
            Ready,
            TbtSubscription(true),
            TbtSubscription(true),
            TbtSubscription(false),
            TbtSubscription(false),
            FromHost(RouteEnded(ROUTE)),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn clones_share_eight_ordered_slots_for_turns_module_changes_and_audio() {
    Host::default()
        .connect(65536, |mut car, session| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            let other = session.clone();
            session.try_send(Navigation(RouteStarted(ROUTE))).unwrap();
            for distance in (1..=7).rev() {
                other.try_send(change(distance)).unwrap();
            }
            let Err(TrySendError::Full(stop)) = session.try_send(Call(CallCommand::Start {
                muted: false,
                microphone: false,
            })) else {
                panic!("call shares the full navigation queue");
            };
            assert!(matches!(
                stop,
                Call(CallCommand::Start {
                    muted: false,
                    microphone: false
                })
            ));
            assert!(other.send(change(99)).now_or_never().is_none());
            let retry = session.send(stop);
            tokio::pin!(retry);
            assert!(futures_util::poll!(&mut retry).is_pending());
            retry.await.unwrap();
            module(&mut car, proto::NAVI_RUNNING).await;
            for distance in (1..=7).rev() {
                assert_eq!(car.expect(NEXT_TURN).await.body, turn(distance).encode());
            }
            car.expect(NAVI_TTS_INIT).await;
            other.send(Navigation(RouteEnded(ROUTE))).await.unwrap();
            let end = NextTurn::decode_time(&car.expect(NEXT_TURN).await.body).unwrap();
            assert_eq!((end.action, end.next_turn), (3, 24));
            assert!(end.road_name.is_empty());
            assert_eq!((end.total_distance, end.remaining_distance), (0, 0));
            assert_eq!(end.detail, TurnDetail::TimeSeconds(0));
            module(&mut car, proto::NAVI_IDLE).await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn reconnect_replaces_the_handle_and_resets_readiness_and_subscription() {
    let host = Host::default();
    let old = host
        .connect(65536, |mut car, session| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            session
        })
        .await;
    assert!(old.closed().now_or_never().is_some());
    host.connect(65536, |mut car, session| async move {
        assert!(matches!(
            old.try_send(change(30)),
            Err(TrySendError::Closed(_))
        ));
        assert!(old.send(change(20)).await.is_err());
        session.send(Navigation(RouteStarted(ROUTE))).await.unwrap();
        car.introduce("20062104").await;
        module(&mut car, proto::NAVI_RUNNING).await;
        session.send(change(40)).await.unwrap();
        car.expect_silence(Duration::from_millis(10)).await;
        start(&mut car).await;
        session.send(change(10)).await.unwrap();
        assert_eq!(car.expect(NEXT_TURN).await.body, turn(10).encode());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn repeated_hu_info_and_version_do_not_reset_navigation_or_repeat_ready() {
    let host = Host::default();
    host.connect(65536, |mut car, session| async move {
        car.introduce("20062100").await;
        session.send(Navigation(RouteStarted(ROUTE))).await.unwrap();
        module(&mut car, proto::NAVI_RUNNING).await;
        car.send(HU_INFO, &[]).await;
        car.send(HU_PROTOCOL_VERSION, &[8, 3, 16, 0]).await;
        car.ask(&[TURN_BY_TURN]).await;
    })
    .await;
    assert_eq!(
        *host.events.lock().unwrap(),
        [Ready, FromHost(RouteStarted(ROUTE))]
    );
}

#[tokio::test(start_paused = true)]
async fn oversized_turn_is_dropped_without_losing_the_session() {
    Host::default()
        .connect(65536, |mut car, session| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            let mut large = turn(90);
            large.road_name = "x".repeat(frame::max_body(frame::CMD) as usize);
            session
                .send(Navigation(TurnChanged(ROUTE, large)))
                .await
                .unwrap();
            session.send(change(80)).await.unwrap();
            assert_eq!(car.expect(NEXT_TURN).await.body, turn(80).encode());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn an_incoming_stop_precedes_a_queued_turn() {
    Host::default()
        .connect(65536, |mut car, session| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            for _ in 0..3 {
                car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
                    .now_or_never()
                    .unwrap();
            }
            car.send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[TURN_BY_TURN]))
                .now_or_never()
                .unwrap();
            session.try_send(change(60)).unwrap();
            session.try_send(Navigation(RouteEnded(ROUTE))).unwrap();
            module(&mut car, proto::NAVI_IDLE).await;
            start(&mut car).await;
            session.send(change(50)).await.unwrap();
            assert_eq!(car.expect(NEXT_TURN).await.body, turn(50).encode());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn sustained_input_yields_one_command_per_eight_frames() {
    use tokio::io::AsyncWriteExt;
    let host = Host::default();
    host.connect(65536, |mut car, session| async move {
        car.introduce("20062100").await;
        let message = frame::encode(
            frame::CMD,
            HU_DATA_SUBSCRIBE_START,
            0,
            &module_list(&[TURN_BY_TURN]),
        );
        let burst = [
            frame::outer_head(frame::CMD, message.len()).to_vec(),
            message,
        ]
        .concat()
        .repeat(1024);
        car.pipe.write_all(&burst).now_or_never().unwrap().unwrap();
        session.try_send(Navigation(RouteStarted(ROUTE))).unwrap();
        session.try_send(Navigation(RouteEnded(ROUTE))).unwrap();
        module(&mut car, proto::NAVI_RUNNING).await;
        module(&mut car, proto::NAVI_IDLE).await;
        car.ask(&[TURN_BY_TURN]).await;
    })
    .await;
    let events = host.events.lock().unwrap();
    assert_eq!(events.len(), 1024 + 3);
    assert_eq!(events[0], Ready);
    assert_eq!(events[1 + 8], FromHost(RouteStarted(ROUTE)));
    assert_eq!(events[2 + 16], FromHost(RouteEnded(ROUTE)));
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == TbtSubscription(true))
            .count(),
        1024
    );
}

#[derive(Default)]
struct TimedTurn(Option<std::time::Instant>);

impl SessionBehavior for TimedTurn {
    fn audio_profile(&self) -> crate::AudioProfile {
        crate::AudioProfile {
            assistant: crate::AssistantMode::VrHalfDuplex,
            ..Default::default()
        }
    }

    fn subscriptions(&self) -> Subscriptions {
        Subscriptions {
            navigation: true,
            media: false,
        }
    }

    fn on_event(&mut self, now: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
        match event {
            TbtSubscription(true) => self.0 = Some(now + Duration::from_millis(100)),
            TbtSubscription(false) | FromHost(RouteEnded(ROUTE)) => {
                assert!(self.0.take().is_some(), "Tick ran before cancellation");
                return vec![SessionAction::SetNaviModule(crate::NavigationStatus::Idle)];
            }
            SessionEvent::Tick { .. } => {
                assert!(now >= self.0.take().unwrap());
                return vec![SessionAction::SendNextTurn(turn(30))];
            }
            _ => {}
        }
        Vec::new()
    }

    fn next_deadline(&self) -> Option<std::time::Instant> {
        self.0
    }
}

#[tokio::test(start_paused = true)]
async fn ready_cancellations_precede_tick_but_sustained_input_cannot_starve_it() {
    enum Input {
        Stop,
        RouteEnd,
        Burst,
    }
    for input in [Input::Stop, Input::RouteEnd, Input::Burst] {
        let watched = Watched {
            behavior: Some(Box::new(|| Box::<TimedTurn>::default())),
            ..Default::default()
        };
        let ports = ports(
            Arc::new(Outlet::new()),
            &watched,
            home(),
            Arc::new(Report::new()),
            no_location(),
        );
        let settings = Machine::default();
        let (device, pipe) = tokio::io::duplex(65536);
        let mut car = Car { pipe };
        let mut session = Box::pin(run(device, &settings, None, &ports));
        tokio::select! {
            result = &mut session => panic!("premature disconnect: {result:?}"),
            _ = async {
                car.greet(3).await;
                car.expect(MODULE_STATUS).await;
                start(&mut car).await;
            } => {}
        }

        // Keep the session unpolled until both input and the timer are ready.
        let frames = if matches!(input, Input::Burst) { 64 } else { 4 };
        let media = module_list(&[MEDIA]);
        for _ in 0..frames {
            car.send(HU_DATA_SUBSCRIBE_START, &media).await;
        }
        match input {
            Input::Stop => {
                car.send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[TURN_BY_TURN]))
                    .await
            }
            Input::RouteEnd => watched
                .handle()
                .try_send(Navigation(RouteEnded(ROUTE)))
                .unwrap(),
            // The reply marks the end of the burst on the wire.
            Input::Burst => car.send(HU_GO_TO_FOREGROUND, &[]).await,
        }
        tokio::time::advance(Duration::from_millis(101)).await;
        let peer = async move {
            if matches!(input, Input::Burst) {
                assert_eq!(car.expect(NEXT_TURN).await.body, turn(30).encode());
                car.expect(GO_TO_FOREGROUND_RESPONSE).await;
            } else {
                module(&mut car, proto::NAVI_IDLE).await;
            }
        };
        let (result, ()) = tokio::join!(session, peer);
        result.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn queued_route_end_precedes_tick_while_vr_write_is_pending() {
    use super::transport::{confirm_info, gated_info, Gated};
    let watched = Watched {
        behavior: Some(Box::new(|| Box::<TimedTurn>::default())),
        ..Default::default()
    };
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, mut gates) = mpsc::channel(1);
    let settings = Machine::default();
    let peer = async {
        let mut car = Car { pipe };
        let info = gated_info(&mut car, &mut gates).await;
        confirm_info(&mut car, info).await;
        start(&mut car).await;
        let session = watched.handle();
        session
            .try_send(HostCommand::Assistant(crate::AssistantCommand::Start {
                microphone: false,
            }))
            .unwrap();
        session
            .try_send(HostCommand::Assistant(crate::AssistantCommand::Reply))
            .unwrap();
        session
            .try_send(HostCommand::Assistant(crate::AssistantCommand::Data {
                timestamp_ms: 0,
                data: vec![1, 2],
            }))
            .unwrap();
        car.expect(MODULE_STATUS).await;
        gates.recv().await.unwrap().send(Ok(())).unwrap();
        car.expect(VR_INIT).await;
        let pending = gates.recv().await.unwrap();
        session.try_send(Navigation(RouteEnded(ROUTE))).unwrap();
        car.expect_silence(Duration::from_millis(101)).await;
        pending.send(Ok(())).unwrap();
        car.expect(VR_DATA).await;
        gates.recv().await.unwrap().send(Ok(())).unwrap();
        module(&mut car, proto::NAVI_IDLE).await;
        gates.recv().await.unwrap().send(Ok(())).unwrap();
    };
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &settings, None, &ports),
        peer
    );
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_continuously_refilled_host_fifo_yields_to_the_due_tick() {
    struct BusyHost {
        handle: Arc<std::sync::OnceLock<SessionHandle>>,
        remaining: usize,
        deadline: Option<std::time::Instant>,
    }
    impl SessionBehavior for BusyHost {
        fn on_event(&mut self, now: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
            match event {
                Ready => {
                    self.deadline = Some(now);
                    self.handle
                        .get()
                        .unwrap()
                        .try_send(Navigation(RouteStarted(ROUTE)))
                        .unwrap();
                }
                FromHost(RouteStarted(_)) => {
                    self.remaining -= 1;
                    if self.remaining > 0 {
                        self.handle
                            .get()
                            .unwrap()
                            .try_send(Navigation(RouteStarted(ROUTE)))
                            .unwrap();
                    }
                }
                SessionEvent::Tick { .. } => {
                    assert_eq!(self.remaining, 24);
                    self.deadline = None;
                    return vec![SessionAction::SetNaviModule(crate::NavigationStatus::Idle)];
                }
                _ => {}
            }
            Vec::new()
        }
        fn next_deadline(&self) -> Option<std::time::Instant> {
            self.deadline
        }
    }
    let handle = Arc::new(std::sync::OnceLock::new());
    let shared = handle.clone();
    let watched = Watched {
        behavior: Some(Box::new(move || {
            Box::new(BusyHost {
                handle: shared.clone(),
                remaining: 32,
                deadline: None,
            })
        })),
        ..Default::default()
    };
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let settings = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let mut car = Car { pipe };
    let mut session = Box::pin(run(device, &settings, None, &ports));
    assert!(futures_util::poll!(&mut session).is_pending());
    handle.set(watched.handle()).unwrap();
    let peer = async move {
        car.greet(2).await;
        car.expect(MODULE_STATUS).await;
        module(&mut car, proto::NAVI_IDLE).await;
    };
    let (result, ()) = tokio::join!(session, peer);
    result.unwrap();
}

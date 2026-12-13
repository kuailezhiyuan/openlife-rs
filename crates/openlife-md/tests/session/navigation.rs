use super::*;
use crate::{
    link::Subscriptions,
    subscription::{MEDIA, TURN_BY_TURN},
    NavigationCommand::{SendTurn, SetModule},
    NavigationCommit, NavigationControl, NavigationResult,
    NavigationResult::{Applied, NotReady, NotSubscribed},
    NavigationStatus::{Idle, Running},
    NavigationSubscription, NextTurn, TurnDetail,
};
use futures_util::FutureExt;
use tokio::sync::mpsc::error::TrySendError;

#[derive(Default)]
struct Host {
    outlet: Arc<Outlet>,
    control: Mutex<Option<NavigationControl>>,
    events: Mutex<Vec<Event>>,
}

impl Delegate for Host {
    fn navigation(&self, control: NavigationControl) {
        if let Some(previous) = self.control.lock().unwrap().replace(control) {
            assert!(previous.closed().now_or_never().is_some());
        }
    }

    fn subscriptions(&self) -> Subscriptions {
        Subscriptions {
            navigation: true,
            ..Default::default()
        }
    }

    fn event(&self, event: Event) {
        if matches!(
            event,
            Event::NavigationReady | Event::NavigationSubscription(_)
        ) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn session(&self, up: bool) {
        if !up {
            let old = self.control.lock().unwrap().take().unwrap();
            assert!(!old.subscription().active);
            assert_eq!(
                old.try_submit(SetModule(Idle)).unwrap_err(),
                TrySendError::Closed(SetModule(Idle))
            );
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

impl Host {
    async fn connect<F: std::future::Future>(
        &self,
        capacity: usize,
        drive: impl FnOnce(Car, NavigationControl) -> F,
    ) -> F::Output {
        let (device, pipe) = tokio::io::duplex(capacity);
        let ports = ports(
            self.outlet.clone(),
            self,
            home(),
            Arc::new(Report::new()),
            no_location(),
        );
        let settings = Machine::default();
        let peer = async {
            let control = self
                .control
                .lock()
                .unwrap()
                .clone()
                .expect("session supplied a handle");
            drive(Car { pipe }, control).await
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            // Poll the session first so the delegate has run before the car speaks.
            let (result, output) = tokio::join!(biased; run(device, &settings, None, &ports), peer);
            result.expect("clean disconnect");
            output
        })
        .await
        .expect("navigation session made progress")
    }
}

fn snapshot(sequence: u64, active: bool) -> NavigationSubscription {
    NavigationSubscription { sequence, active }
}

fn applied(sequence: u64, active: bool) -> NavigationResult {
    Applied(NavigationCommit {
        subscription: snapshot(sequence, active),
    })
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

async fn start(car: &mut Car) {
    car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[TURN_BY_TURN]))
        .await;
    car.ask(&[TURN_BY_TURN]).await;
}

#[tokio::test(start_paused = true)]
async fn ready_waits_for_the_whole_initial_module_report() {
    let host = &Host::default();
    // Only the outer header fits. The session cannot finish writing the
    // module report until the car starts reading it.
    host.connect(frame::OUTER_HEAD, |mut car, nav| async move {
        assert_eq!(
            nav.execute(SetModule(Running))
                .now_or_never()
                .unwrap()
                .unwrap(),
            NotReady
        );
        car.greet(2).await;
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(host.events.lock().unwrap().is_empty());
        let mut early = nav.try_submit(SendTurn(turn(100))).unwrap();
        assert_eq!(early.try_recv().unwrap().unwrap(), NotReady);
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 0), (6, 0), (8, 0), (9, 0)])
        );
        assert_eq!(*host.events.lock().unwrap(), [Event::NavigationReady]);

        let running = nav.try_submit(SetModule(Running)).unwrap();
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
        assert_eq!(running.await.unwrap().unwrap(), applied(0, false));
        assert_eq!(
            nav.execute(SendTurn(turn(90))).await.unwrap(),
            NotSubscribed
        );
        car.ask(&[TURN_BY_TURN]).await;
    })
    .await;
}

#[tokio::test]
async fn only_valid_turn_start_and_stop_advance_the_subscription_even_on_repeats() {
    let host = Host::default();
    host.connect(65536, |mut car, nav| async move {
        car.introduce("20062100").await;
        let mut malformed = module_list(&[TURN_BY_TURN]);
        malformed[1] = 2; // Declares two entries but carries only one.
        car.send(HU_DATA_SUBSCRIBE_START, &malformed).await;
        car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
            .await;
        assert_eq!(
            car.ask(&[TURN_BY_TURN]).await.body,
            proto::data_subscribe_done(&[(TURN_BY_TURN, true)])
        );
        assert_eq!(nav.subscription(), snapshot(0, false));

        start(&mut car).await;
        start(&mut car).await;
        assert_eq!(nav.subscription(), snapshot(2, true));
        assert_eq!(
            nav.execute(SendTurn(turn(80))).await.unwrap(),
            applied(2, true)
        );
        assert_eq!(car.expect(NEXT_TURN).await.body, turn(80).encode());
        for sequence in [3, 4] {
            car.send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[TURN_BY_TURN]))
                .await;
            car.ask(&[TURN_BY_TURN]).await;
            assert_eq!(nav.subscription(), snapshot(sequence, false));
        }
        assert_eq!(
            nav.execute(SendTurn(turn(70))).await.unwrap(),
            NotSubscribed
        );
        assert_eq!(
            nav.execute(SetModule(Idle)).await.unwrap(),
            applied(4, false)
        );
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_IDLE)
        );
    })
    .await;
    assert_eq!(
        *host.events.lock().unwrap(),
        [
            Event::NavigationReady,
            Event::NavigationSubscription(snapshot(1, true)),
            Event::NavigationSubscription(snapshot(2, true)),
            Event::NavigationSubscription(snapshot(3, false)),
            Event::NavigationSubscription(snapshot(4, false)),
        ]
    );
}

#[tokio::test]
async fn clones_share_one_bounded_fifo_for_module_changes_and_turns() {
    Host::default()
        .connect(65536, |mut car, nav| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            let other = nav.clone();
            let mut receipts = vec![nav.try_submit(SetModule(Running)).unwrap()];
            for distance in (1..=7).rev() {
                receipts.push(other.try_submit(SendTurn(turn(distance))).unwrap());
            }
            assert_eq!(
                nav.try_submit(SetModule(Idle)).unwrap_err(),
                TrySendError::Full(SetModule(Idle))
            );
            let idle = nav.execute(SetModule(Idle));
            tokio::pin!(idle);
            assert!(futures_util::poll!(&mut idle).is_pending());
            assert_eq!(idle.await.unwrap(), applied(1, true));
            for receipt in receipts {
                assert_eq!(receipt.await.unwrap().unwrap(), applied(1, true));
            }
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
            );
            for distance in (1..=7).rev() {
                assert_eq!(car.expect(NEXT_TURN).await.body, turn(distance).encode());
            }
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::NAVI_MODULE, proto::NAVI_IDLE)
            );
        })
        .await;
}

#[tokio::test]
async fn an_incoming_stop_precedes_a_queued_turn() {
    Host::default()
        .connect(65536, |mut car, nav| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            // The STOP is buffered behind other messages when the command arrives.
            for _ in 0..3 {
                car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
                    .now_or_never()
                    .unwrap();
            }
            car.send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[TURN_BY_TURN]))
                .now_or_never()
                .unwrap();
            assert!(nav.subscription().active);
            let queued = nav.try_submit(SendTurn(turn(60))).unwrap();
            assert_eq!(queued.await.unwrap().unwrap(), NotSubscribed);
            assert!(!nav.subscription().active);
            start(&mut car).await;
            assert_eq!(
                nav.execute(SendTurn(turn(50))).await.unwrap(),
                applied(3, true)
            );
            assert_eq!(car.expect(NEXT_TURN).await.body, turn(50).encode());
        })
        .await;
}

#[tokio::test]
async fn reconnect_replaces_the_handle_and_resets_readiness_and_subscription() {
    let host = Host::default();
    let old = host
        .connect(65536, |mut car, nav| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            assert!(nav.subscription().active);
            nav
        })
        .await;
    assert!(!old.subscription().active);
    host.connect(65536, |mut car, nav| async move {
        assert_eq!(nav.execute(SetModule(Running)).await.unwrap(), NotReady);
        car.introduce("20062104").await;
        assert_eq!(nav.subscription(), snapshot(0, false));
        assert_eq!(
            nav.execute(SendTurn(turn(40))).await.unwrap(),
            NotSubscribed
        );
        start(&mut car).await;
        assert_eq!(nav.subscription(), snapshot(1, true));
        assert_eq!(
            old.try_submit(SetModule(Running)).unwrap_err(),
            TrySendError::Closed(SetModule(Running))
        );
        assert_eq!(
            old.execute(SendTurn(turn(30))).await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            nav.execute(SendTurn(turn(20))).await.unwrap(),
            applied(1, true)
        );
        assert_eq!(car.expect(NEXT_TURN).await.body, turn(20).encode());
    })
    .await;
}

#[tokio::test]
async fn the_legacy_outlet_works_without_opting_into_navigation_events() {
    let watched = Watched {
        offers: Subscriptions {
            navigation: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();
    let ports = ports(
        outlet,
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let (device, pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        start(&mut car).await;
        sink.next_turn(turn(10)).unwrap();
        assert_eq!(car.expect(NEXT_TURN).await.body, turn(10).encode());
    };
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
    assert!(matches!(
        watched.events.lock().unwrap().as_slice(),
        [
            Event::Subscription {
                service: HU_DATA_SUBSCRIBE_START,
                ..
            },
            Event::Subscription {
                service: HU_DATA_SUBSCRIBE,
                ..
            }
        ]
    ));
}

#[tokio::test]
async fn repeated_hu_info_does_not_reset_a_running_module() {
    let host = &Host::default();
    host.connect(65536, |mut car, nav| async move {
        car.introduce("20062100").await;
        assert_eq!(
            nav.execute(SetModule(Running)).await.unwrap(),
            applied(0, false)
        );
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(2, 1)
        );
        car.send(HU_INFO, &[]).await;
        car.send(HU_PROTOCOL_VERSION, &[8, 3, 16, 0]).await;
        assert_eq!(*host.events.lock().unwrap(), [Event::NavigationReady]);
        car.ask(&[TURN_BY_TURN]).await;
    })
    .await;
}

#[tokio::test]
async fn oversized_turn_returns_an_error_without_losing_the_session() {
    Host::default()
        .connect(65536, |mut car, nav| async move {
            car.introduce("20062100").await;
            start(&mut car).await;
            let mut large = turn(90);
            large.road_name = "x".repeat(frame::max_body(frame::CMD) as usize);
            assert_eq!(
                nav.execute(SendTurn(large)).await.unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(
                nav.execute(SendTurn(turn(80))).await.unwrap(),
                applied(1, true)
            );
            assert_eq!(car.expect(NEXT_TURN).await.body, turn(80).encode());
        })
        .await;
}

#[tokio::test]
async fn sustained_input_yields_one_command_per_eight_frames() {
    use tokio::io::AsyncWriteExt;
    Host::default()
        .connect(65536, |mut car, nav| async move {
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
            // Buffer the whole burst and both commands before yielding to the writer.
            car.pipe.write_all(&burst).now_or_never().unwrap().unwrap();
            let idle = nav.try_submit(SetModule(Idle)).unwrap();
            let running = nav.try_submit(SetModule(Running)).unwrap();
            assert_eq!(idle.await.unwrap().unwrap(), applied(8, true));
            assert_eq!(running.await.unwrap().unwrap(), applied(16, true));
            for state in [proto::NAVI_IDLE, proto::NAVI_RUNNING] {
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_status(proto::NAVI_MODULE, state)
                );
            }
            car.ask(&[TURN_BY_TURN]).await;
            assert_eq!(nav.subscription(), snapshot(1024, true));
        })
        .await;
}

#[tokio::test]
async fn delayed_receipt_distinguishes_start_before_and_after_running() {
    for early in [true, false] {
        Host::default()
            .connect(65536, |mut car, nav| async move {
                car.introduce("20062100").await;
                start(&mut car).await;
                assert_eq!(nav.subscription(), snapshot(1, true));
                let running = nav.try_submit(SetModule(Running)).unwrap();
                if early {
                    car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[TURN_BY_TURN]))
                        .now_or_never()
                        .unwrap();
                }
                car.expect(MODULE_STATUS).await;
                if !early {
                    car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[TURN_BY_TURN]))
                        .await;
                }
                // The latest subscription is identical by the time we read either receipt.
                car.ask(&[TURN_BY_TURN]).await;
                assert_eq!(nav.subscription(), snapshot(2, true));
                assert_eq!(
                    running.await.unwrap().unwrap(),
                    applied(if early { 2 } else { 1 }, true)
                );
            })
            .await;
    }
}

#[tokio::test]
async fn disconnect_before_hu_info_wakes_closed_and_replaces_the_controller() {
    let host = Host::default();
    let old = host
        .connect(65536, |car, nav| async move {
            assert!(nav.closed().now_or_never().is_none());
            drop(car);
            nav.closed().await;
            nav
        })
        .await;
    assert!(host.events.lock().unwrap().is_empty());
    assert!(host.control.lock().unwrap().is_some());
    host.connect(65536, |mut car, nav| async move {
        assert!(old.closed().now_or_never().is_some());
        assert!(nav.closed().now_or_never().is_none());
        assert_eq!(nav.execute(SetModule(Running)).await.unwrap(), NotReady);
        car.introduce("20062104").await;
        assert_eq!(
            nav.execute(SetModule(Running)).await.unwrap(),
            applied(0, false)
        );
        car.expect(MODULE_STATUS).await;
    })
    .await;
}

#[tokio::test]
async fn closed_wakes_after_all_feeds_are_reusable_on_eof_and_cancellation() {
    let host = Host::default();
    let ports = ports(
        host.outlet.clone(),
        &host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let settings = Machine::default();
    for cancel in [false, true] {
        let (device, peer) = tokio::io::duplex(65536);
        let mut session = Box::pin(run(device, &settings, None, &ports));
        assert!(futures_util::poll!(&mut session).is_pending());
        let control = host.control.lock().unwrap().clone().unwrap();
        let assert_returned =
            close::watch_feeds(host.outlet.clone(), async move { control.closed().await });
        if cancel {
            drop(session);
        } else {
            drop(peer);
            session.await.expect("clean EOF");
        }
        assert_returned();
    }
}

use super::transport::{confirm_info, gated_info, Gated};
use super::*;
use crate::SessionEvent::{TtsEnded, TtsStarting};
use std::time::Instant as Deadline;

struct OrderedPrompt {
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl SessionBehavior for OrderedPrompt {
    fn on_event(&mut self, _now: Deadline, event: SessionEvent) -> Vec<SessionAction> {
        let actions = match event {
            TtsStarting => vec![
                SessionAction::SetNaviModule(crate::NavigationStatus::Running),
                SessionAction::EmitTtsInit,
            ],
            TtsEnded => vec![SessionAction::SetNaviModule(crate::NavigationStatus::Idle)],
            _ => return Vec::new(),
        };
        self.events.lock().unwrap().push(event);
        actions
    }
}

fn ordered_prompt(events: Arc<Mutex<Vec<SessionEvent>>>) -> Watched {
    Watched {
        behavior: Some(Box::new(move || {
            Box::new(OrderedPrompt {
                events: events.clone(),
            })
        })),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn prompt_backlog_closes_immediately_only_on_format_change() {
    let watched = Watched::default();
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        sink.navi(Navi::Format {
            rate: 16_000,
            channels: 1,
        });
        // Fill the backlog with Format + seven packets, then overflow it mid-stream.
        for (rate, packets, accepted) in [(16_000, 7, 7), (24_000, 32, 8)] {
            for n in 0..packets {
                sink.navi(Navi::Pcm {
                    timestamp_ms: n * 20,
                    data: vec![n as u8, 0],
                });
            }
            sink.navi(Navi::Ended);
            sink.navi(Navi::Format {
                rate: 24_000,
                channels: 1,
            });
            assert_eq!(
                car.expect(NAVI_TTS_INIT).await.body,
                proto::media_init(rate, 1)
            );
            for n in 0..accepted {
                assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [n, 0]);
            }
            let last_data = Instant::now();
            car.expect(NAVI_TTS_END).await;
            assert_eq!(
                last_data.elapsed(),
                Duration::from_millis(if rate == 16_000 { 0 } else { 1500 })
            );
        }
    };
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn tts_init_follows_navi_module_immediately_without_waiting_for_tick() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let watched = ordered_prompt(events.clone());
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        sink.navi(Navi::Format {
            rate: 24000,
            channels: 1,
        });
        for explicit in [true, false] {
            let start = Instant::now();
            for n in [1, 2] {
                sink.navi(Navi::Pcm {
                    timestamp_ms: n,
                    data: vec![n as u8, 0],
                });
            }
            if explicit {
                sink.navi(Navi::Ended);
            }
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
            );
            assert_eq!(
                car.expect(NAVI_TTS_INIT).await.body,
                proto::media_init(24000, 1)
            );
            assert_eq!(start.elapsed(), Duration::ZERO);
            for n in [1, 2] {
                let pcm = car.expect(NAVI_TTS_DATA).await;
                assert_eq!(pcm.timestamp_ms, Some(n));
                assert_eq!(pcm.body, [n as u8, 0]);
            }
            car.expect(NAVI_TTS_END).await;
            assert_eq!(start.elapsed(), Duration::from_millis(1500));
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::NAVI_MODULE, proto::NAVI_IDLE)
            );
            sink.navi(Navi::Ended);
            car.expect_silence(Duration::from_millis(10)).await;
        }
    };
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        [TtsStarting, TtsEnded, TtsStarting, TtsEnded]
    );
}

#[tokio::test(start_paused = true)]
async fn tts_starting_orders_navi_before_emit_even_when_behavior_reverses_them() {
    struct ReversedPrompt;
    impl SessionBehavior for ReversedPrompt {
        fn on_event(&mut self, _now: Deadline, event: SessionEvent) -> Vec<SessionAction> {
            match event {
                TtsStarting => vec![
                    SessionAction::EmitTtsInit,
                    SessionAction::SetNaviModule(crate::NavigationStatus::Running),
                ],
                _ => Vec::new(),
            }
        }
    }
    let watched = Watched {
        behavior: Some(Box::new(|| Box::new(ReversedPrompt))),
        ..Default::default()
    };
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        let info = gated_info(&mut car, &mut gates).await;
        confirm_info(&mut car, info).await;
        sink.navi(Navi::Pcm {
            timestamp_ms: 1,
            data: vec![1, 2],
        });
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
        let module = gates.recv().await.unwrap();
        car.expect_silence(Duration::from_millis(50)).await;
        module.send(Ok(())).unwrap();
        car.expect(NAVI_TTS_INIT).await;
        gates.recv().await.unwrap().send(Ok(())).unwrap();
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [1, 2]);
        gates.recv().await.unwrap().send(Ok(())).unwrap();
    };
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &settings, None, &ports),
        peer
    );
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn tts_init_waits_for_the_navigation_module_write() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let watched = ordered_prompt(events.clone());
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        let info = gated_info(&mut car, &mut gates).await;
        confirm_info(&mut car, info).await;
        sink.navi(Navi::Pcm {
            timestamp_ms: 7,
            data: vec![1, 2],
        });
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
        let module = gates.recv().await.unwrap();
        car.expect_silence(Duration::from_millis(150)).await;
        assert_eq!(*events.lock().unwrap(), [TtsStarting]);
        module.send(Ok(())).unwrap();
        car.expect(NAVI_TTS_INIT).await;
        gates.recv().await.unwrap().send(Ok(())).unwrap();
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [1, 2]);
        gates.recv().await.unwrap().send(Ok(())).unwrap();
    };
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &settings, None, &ports),
        peer
    );
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn initial_module_report_preserves_a_prompt_started_during_the_greeting_delay() {
    let watched = ordered_prompt(Arc::default());
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let settings = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async move {
        let mut car = Car { pipe };
        car.greet(2).await;
        let start = Instant::now();
        sink.navi(Navi::Pcm {
            timestamp_ms: 1,
            data: vec![1, 2],
        });
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
        car.expect(NAVI_TTS_INIT).await;
        car.expect(NAVI_TTS_DATA).await;
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_statuses(&[(1, 0), (2, 1), (3, 0), (4, 0), (6, 0), (8, 0), (9, 0)])
        );
        assert_eq!(start.elapsed(), Duration::from_millis(500));
    };
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn prompt_sharing_navi_waits_for_an_in_flight_route_write() {
    #[derive(Default)]
    struct SharedNavi(StandardBehavior);

    impl SessionBehavior for SharedNavi {
        fn tts_requires_navi(&self) -> bool {
            true
        }

        fn on_event(&mut self, now: Deadline, event: SessionEvent) -> Vec<SessionAction> {
            self.0.on_event(now, event)
        }
    }

    let watched = Watched {
        behavior: Some(Box::new(|| Box::<SharedNavi>::default())),
        ..Default::default()
    };
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(4096);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    let settings = Machine::default();
    let peer = async {
        let mut car = Car { pipe };
        let info = gated_info(&mut car, &mut gates).await;
        confirm_info(&mut car, info).await;
        watched
            .handle()
            .try_send(HostCommand::Navigation(HostNavigation::RouteStarted(
                RouteId(1),
            )))
            .unwrap();
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
        let module = gates.recv().await.unwrap();
        sink.navi(Navi::Pcm {
            timestamp_ms: 7,
            data: vec![3, 4],
        });
        car.expect_silence(Duration::from_millis(150)).await;
        module.send(Ok(())).unwrap();
        car.expect(NAVI_TTS_INIT).await;
        gates.recv().await.unwrap().send(Ok(())).unwrap();
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [3, 4]);
        gates.recv().await.unwrap().send(Ok(())).unwrap();
    };
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &settings, None, &ports),
        peer
    );
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn queued_call_end_opens_and_closes_prompt_without_tick() {
    use crate::{CallCommand, HostCommand::Call};
    let watched = ordered_prompt(Default::default());
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let (device, pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    let peer = async {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        let session = watched.handle();
        session
            .try_send(Call(CallCommand::Start {
                muted: false,
                microphone: false,
            }))
            .unwrap();
        session.try_send(Call(CallCommand::End)).unwrap();
        for id in [MODULE_STATUS, NAVI_TTS_INIT, NAVI_TTS_END, MODULE_STATUS] {
            car.expect(id).await;
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(run(device, &settings, None, &ports), peer)
    })
    .await
    .unwrap();
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn oversized_navigation_pcm_does_not_start_or_disconnect_the_player() {
    let host = Watched::default();
    let ports = ports(
        Arc::new(Outlet::new()),
        &host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        sink.navi(Navi::Pcm {
            timestamp_ms: 0,
            data: vec![0; frame::max_body(frame::TTS) as usize + 2],
        });
        car.expect_silence(Duration::from_millis(10)).await;
        sink.navi(Navi::Pcm {
            timestamp_ms: 20,
            data: vec![1, 2],
        });
        car.expect(NAVI_TTS_INIT).await;
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [1, 2]);
    };
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
}

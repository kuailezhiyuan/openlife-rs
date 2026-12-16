use super::*;
use crate::{vehicle::Speed, NextTurn, TurnDetail, VehicleData};

#[tokio::test]
async fn typed_events_reach_the_host_on_their_original_channels() {
    let (device, pipe) = tokio::io::duplex(65536);
    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let peer = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        car.send(0x68008, &[8, 34]).await;
        car.send(0x6800e, &[0, 0, 0, 2, 3, 0, 1, 0, 2]).await;
        car.send(0x18028, &[8, 4, 16, 1]).await;
        car.send(0x1800f, &[8, 37]).await;
        let message = frame::encode(7, 0x1800f, 23, &[8, 38]);
        frame::write_chunk(&mut car.pipe, 7, &message)
            .await
            .unwrap();
        car.ask(&[0]).await;
    });
    run(device, &Machine::default(), None, &ports)
        .await
        .unwrap();
    peer.await.unwrap();
    let events = watched.events.lock().unwrap();
    assert_eq!(events[0], Event::Input(InputEvent::Key(34)));
    assert!(matches!(events[1], Event::Input(InputEvent::Packed(_))));
    assert_eq!(
        events[2],
        Event::ModuleControl(proto::ModuleControl {
            module: 4,
            state: 1
        })
    );
    for (i, channel, timestamp_ms, speed) in [(3, 1, None, 37), (4, 7, Some(23), 38)] {
        assert_eq!(
            events[i],
            Event::Vehicle {
                channel,
                timestamp_ms,
                data: VehicleData::Speed(Speed {
                    speed,
                    timestamp_ms: None
                })
            }
        );
    }
    assert!(matches!(
        events[5],
        Event::Subscription {
            service: 0x18043,
            ..
        }
    ));
}

#[tokio::test(start_paused = true)]
async fn navigation_and_metadata_have_independent_start_stop() {
    let (device, pipe) = tokio::io::duplex(65536);
    let watched = Watched {
        behavior: Some(Box::new(|| Box::new(navigation::Subscribed::with_media()))),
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
    let peer = async {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        let session = watched.handle();
        let change = |turn| HostCommand::Navigation(HostNavigation::TurnChanged(RouteId(1), turn));
        let mut turn = NextTurn {
            action: 1,
            next_turn: 7,
            road_name: String::new(),
            total_distance: 40,
            remaining_distance: 9,
            detail: TurnDetail::TimeSeconds(12),
        };
        session.send(change(turn.clone())).await.unwrap();
        car.expect_silence(Duration::from_millis(10)).await;
        car.send(0x18045, &[8, 2, 18, 2, 8, 0]).await;
        car.ask(&[1]).await;
        session.send(change(turn.clone())).await.unwrap();
        car.expect_silence(Duration::from_millis(10)).await;
        car.send(0x18045, &module_list(&[0])).await;
        assert_eq!(
            car.ask(&[0, 1, 2]).await.body,
            [8, 3, 18, 4, 8, 0, 16, 1, 18, 4, 8, 1, 16, 0, 18, 4, 8, 2, 16, 1]
        );
        let show = turn.clone();
        session.send(change(show.clone())).await.unwrap();
        turn.action = 2;
        turn.detail = TurnDetail::Icon(vec![10, 20]);
        session.send(change(turn.clone())).await.unwrap();
        assert_eq!(car.expect(0x10030).await.body, show.encode());
        assert_eq!(car.expect(0x10030).await.body, turn.encode());
        car.send(0x18046, &module_list(&[0])).await;
        car.send(0x18045, &module_list(&[2])).await;
        car.ask(&[2]).await;
        session.send(change(turn.clone())).await.unwrap();
        car.expect_silence(Duration::from_millis(10)).await;
        sink.playing(NowPlaying::Track(Track {
            song: Some("A".into()),
            ..Default::default()
        }));
        car.expect(0x10035).await;
        car.send(0x18046, &module_list(&[2])).await;
        car.send(0x18045, &module_list(&[0])).await;
        car.ask(&[0]).await;
        sink.playing(NowPlaying::Track(Track {
            song: Some("B".into()),
            ..Default::default()
        }));
        car.expect_silence(Duration::from_millis(30)).await;
        turn.action = 3;
        session.send(change(turn.clone())).await.unwrap();
        assert_eq!(car.expect(0x10030).await.body, turn.encode());
    };
    let settings = Machine::default();
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
    assert_eq!(
        watched
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(Event::tbt_subscription)
            .collect::<Vec<_>>(),
        [true, false, true]
    );
    let services: Vec<_> = watched
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|event| match event {
            Event::Subscription { service, .. } => *service,
            other => panic!("unexpected protocol event {other:?}"),
        })
        .collect();
    assert_eq!(
        services,
        [
            HU_DATA_SUBSCRIBE,
            HU_DATA_SUBSCRIBE_START,
            HU_DATA_SUBSCRIBE,
            HU_DATA_SUBSCRIBE_STOP,
            HU_DATA_SUBSCRIBE_START,
            HU_DATA_SUBSCRIBE,
            HU_DATA_SUBSCRIBE_STOP,
            HU_DATA_SUBSCRIBE_START,
            HU_DATA_SUBSCRIBE,
        ]
    );
}

#[derive(Default)]
struct Presses(Mutex<Vec<Command>>);
impl Input for Presses {
    fn press(&self, command: Command) -> futures_util::future::BoxFuture<'_, std::io::Result<()>> {
        self.0.lock().unwrap().push(command);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn primary_contact_survives_explicit_second_coordinates() {
    let (device, pipe) = tokio::io::duplex(65536);
    let watched = Watched::default();
    let presses = Arc::new(Presses::default());
    let mut ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    ports.input = presses.clone();
    let peer = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        for action in [0, 2, 1] {
            car.send(0x68001, &[8, action, 16, 8, 24, 9, 32, 0, 40, 0])
                .await;
        }
        car.ask(&[0]).await;
    });
    run(device, &Machine::default(), None, &ports)
        .await
        .unwrap();
    peer.await.unwrap();
    let downs: Vec<_> = presses
        .0
        .lock()
        .unwrap()
        .iter()
        .filter_map(|cmd| match cmd {
            Command::Touch(points) => Some(points[0].down),
            _ => None,
        })
        .collect();
    assert_eq!(downs, [true, true, false]);
    assert!(matches!(
        watched.events.lock().unwrap()[0],
        Event::Input(InputEvent::Action {
            second: Some(Point { x: 0, y: 0 }),
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn gear_observations_and_hu_errors_do_not_send_commands() {
    let (device, pipe) = tokio::io::duplex(65536);
    let observer = Watched::default();
    let report = Arc::new(Report::new());
    let ports = ports(quiet(), &observer, home(), report.clone(), no_location());
    let machine = Machine::default();
    let hu = async {
        let mut car = Car { pipe };
        car.introduce("20772104").await;
        car.send(0x10029, &[8, 0]).await;
        car.send(0x18029, &[8, 128]).await;
        let gear = frame::encode(7, 0x18029, 42, &[8, 99]);
        frame::write_chunk(&mut car.pipe, 7, &gear).await.unwrap();
        car.send(0x18055, b"\x0a\x03E42").await;
        car.ask(&[0]).await;
        let state = report.json(serde_json::Value::Null);
        assert_eq!(state["error_bytes"], 5);
        assert_eq!(state["error_code"], "E42");
        car.send(0x18055, &[10, 2, 65]).await;
        car.ask(&[0]).await;
        let state = report.json(serde_json::Value::Null);
        assert_eq!(state["error_bytes"], 3);
        assert!(state["error_code"].is_null());
    };
    let (result, ()) = tokio::join!(run(device, &machine, None, &ports), hu);
    result.unwrap();
    assert_eq!(
        *observer.gears.lock().unwrap(),
        [(0, 1, None), (99, 7, Some(42))]
    );
}

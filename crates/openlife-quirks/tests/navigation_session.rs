//! HUD navigation behavior observed on the MD wire. See src/profiles/SOURCES.md.
use openlife_md::{
    channels::ChannelEntry,
    frame,
    link::{Delegate, Event, Input, Location, Subscriptions, Voice},
    machine::{Machine, ScreenOverride},
    media::Navi,
    outlet::Sink,
    proto::{self, NAVI_IDLE, NAVI_RUNNING},
    service::*,
    session,
    transport::{Multiplexed, Sender, Transport, WriteCompletion},
    Command, NavigationControl, NextTurn, NowPlaying, Ports, Track, TtsEvent, TurnDetail,
};
use openlife_quirks::{
    policies::navigation::RouteId,
    Matcher, NavigationDriver, NavigationHandle,
    NavigationInput::{self, *},
};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::DuplexStream,
    task::{yield_now, JoinHandle},
    time::{advance, timeout, Instant},
};

const HONDA: &str = "20772104";
const MAZDA: &str = "20622111";
const TBT: &[u8] = &[8, 1, 18, 2, 8, 0];
const A: RouteId = RouteId(1);
const B: RouteId = RouteId(2);
const SHOW: i32 = 1;
const UPDATE: i32 = 2;

// Record transport acceptance, not the time at which the peer happens to read.
type Writes = Arc<Mutex<Vec<(u32, Instant)>>>;
struct Timed<T>(T, Writes, Option<u32>);

impl<T: Transport> Transport for Timed<T> {
    type Rx = T::Rx;
    type Tx = Timed<T::Tx>;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = self.0.split();
        (rx, Timed(tx, self.1, self.2))
    }
}

impl<T: Sender> Sender for Timed<T> {
    async fn start_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<WriteCompletion> {
        let service = frame::decode(chunk.channel, &chunk.body)
            .unwrap()
            .service_type;
        self.send_confirmed(chunk).await?;
        let delay = self.2 == Some(service);
        let at = Instant::now() + Duration::from_millis(800);
        Ok(Box::pin(async move {
            if delay {
                tokio::time::sleep_until(at).await;
            }
            Ok(())
        }))
    }

    async fn send_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        let service = frame::decode(chunk.channel, &chunk.body)
            .unwrap()
            .service_type;
        self.0.send_confirmed(chunk).await?;
        self.1.lock().unwrap().push((service, Instant::now()));
        Ok(())
    }

    async fn send(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        let service = frame::decode(chunk.channel, &chunk.body)
            .unwrap()
            .service_type;
        self.0.send(chunk).await?;
        if matches!(service, MODULE_STATUS | NEXT_TURN) {
            self.1.lock().unwrap().push((service, Instant::now()));
        }
        Ok(())
    }
}

struct Connection {
    control: NavigationControl,
    nav: NavigationHandle,
    task: JoinHandle<io::Result<()>>,
}

#[derive(Default)]
struct Host {
    matcher: Matcher,
    writes: Writes,
    delayed: Option<u32>,
    active: Mutex<Option<Connection>>,
}

impl Delegate for Host {
    fn navigation(&self, control: NavigationControl) {
        let (nav, driver) = NavigationDriver::new(control.clone(), self.matcher.clone());
        let task = tokio::spawn(driver.run());
        assert!(self
            .active
            .lock()
            .unwrap()
            .replace(Connection { control, nav, task })
            .is_none());
    }

    fn subscriptions(&self) -> Subscriptions {
        Subscriptions {
            navigation: true,
            media: true,
        }
    }

    fn event(&self, event: Event) {
        self.nav().on_event(&event).unwrap();
    }

    fn tts(&self, event: TtsEvent) -> io::Result<()> {
        self.nav().on_tts(event)
    }

    fn channel_id(&self, channel: Option<&str>) {
        self.nav().channel_id(channel).unwrap();
    }

    fn session(&self, _: bool) {}
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn screen_chosen(&self) -> ScreenOverride {
        Default::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        Default::default()
    }
}

impl Input for Host {
    fn press(&self, _: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}
impl Location for Host {
    fn fix(&self, _: &str) {}
}
impl Voice for Host {
    fn mic(&self, _: &[u8]) {}
}

impl Host {
    fn nav(&self) -> NavigationHandle {
        self.active.lock().unwrap().as_ref().unwrap().nav.clone()
    }

    fn ports(self: &Arc<Self>) -> Ports<'_> {
        Ports {
            delegate: self.as_ref(),
            input: self.clone(),
            voice: self.clone(),
            location: self.clone(),
            home: Default::default(),
            report: Default::default(),
            outlet: Default::default(),
        }
    }

    async fn connect<F: Future<Output = ()>>(self: &Arc<Self>, drive: impl FnOnce(Car) -> F) {
        let ports = self.ports();
        let (device, pipe) = tokio::io::duplex(65536);
        let settings = Machine::default();
        let peer = async {
            drive(Car {
                pipe,
                nav: self.nav(),
                sink: ports.outlet.sink(),
            })
            .await;
        };
        timeout(Duration::from_secs(10), async {
            // Install the connection through the delegate before polling the peer.
            let (result, ()) = tokio::join!(biased;
                session::run_transport(Timed(Multiplexed(device), self.writes.clone(), self.delayed), &settings, None, &ports), peer
            );
            result.unwrap();
            // The host still owns a handle. Even pre-handshake EOF must stop the driver.
            let connection = self.active.lock().unwrap().take().unwrap();
            connection.task.await.unwrap().unwrap();
            assert!(connection.nav.send(RouteStarted(A)).is_err());
        })
        .await
        .expect("navigation session and driver must finish");
    }
}

struct Car {
    pipe: DuplexStream,
    nav: NavigationHandle,
    sink: Arc<Sink>,
}

fn turn(action: i32, remaining_distance: i32) -> NextTurn {
    NextTurn {
        action,
        next_turn: 7,
        road_name: "River Road".into(),
        total_distance: 900,
        remaining_distance,
        detail: TurnDetail::TimeSeconds(remaining_distance / 10),
    }
}

impl Car {
    fn input(&self, event: NavigationInput) {
        self.nav.send(event).unwrap();
    }

    async fn send(&mut self, id: u32, body: &[u8]) {
        let msg = frame::encode(frame::CMD, id, 0, body);
        frame::write_chunk(&mut self.pipe, frame::CMD, &msg)
            .await
            .unwrap();
    }

    async fn expect(&mut self, id: u32) -> Vec<u8> {
        // A pending read must not let Tokio auto-advance to a later deadline.
        let now = Instant::now();
        let chunk = frame::read_chunk(&mut self.pipe).await.unwrap().unwrap();
        assert_eq!(Instant::now(), now, "late frame {id:#x}");
        assert_eq!(chunk.channel, id >> 16);
        let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
        assert_eq!(msg.service_type, id);
        msg.body
    }

    // A query has a reply but does not change the START sequence. Any extra
    // MODULE_STATUS or NEXT_TURN ahead of the reply fails the assertion.
    async fn query(&mut self) {
        yield_now().await;
        self.send(HU_DATA_SUBSCRIBE, TBT).await;
        assert_eq!(
            self.expect(DATA_SUBSCRIBE_DONE).await,
            [8, 1, 18, 4, 8, 0, 16, 1]
        );
    }

    async fn handshake(&mut self, channel: &str) {
        self.introduce().await;
        self.statistics(channel).await;
    }

    async fn introduce(&mut self) {
        self.send(HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        for id in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO] {
            self.expect(id).await;
        }
        self.query().await;
        self.send(HU_INFO, &[]).await;
        advance(Duration::from_millis(500)).await;
        self.expect(MODULE_STATUS).await;
    }

    async fn statistics(&mut self, channel: &str) {
        let mut stats = Vec::new();
        proto::put_str(&mut stats, 4, channel);
        self.send(HU_STATISTIC_INFO, &stats).await;
        self.expect(MD_AUTHEN_RESULT).await;
        self.expect(FEATURE_CONFIG_REQUEST).await;
        self.expect(CAR_DATA_SUBSCRIBE).await;
    }

    async fn module(&mut self, status: i32) {
        assert_eq!(
            self.expect(MODULE_STATUS).await,
            proto::module_status(2, status)
        );
    }

    async fn maneuver(&mut self, action: i32, distance: i32) {
        let body = self.expect(NEXT_TURN).await;
        assert_eq!(
            NextTurn::decode_time(&body).unwrap(),
            turn(action, distance)
        );
    }

    async fn hide(&mut self) {
        assert_eq!(
            self.expect(NEXT_TURN).await,
            [0x08, 0x03, 0x10, 0x18, 0x1a, 0x00, 0x20, 0x00, 0x28, 0x00, 0x30, 0x00]
        );
    }

    async fn waiting(&mut self) {
        self.handshake(HONDA).await;
        self.send(HU_DATA_SUBSCRIBE_START, TBT).await;
        self.query().await;
        self.input(RouteStarted(A));
        self.input(TurnChanged(A, turn(SHOW, 800)));
        self.module(NAVI_RUNNING).await;
        self.input(TurnChanged(A, turn(UPDATE, 350)));
        self.query().await;
    }
}

#[tokio::test(start_paused = true)]
async fn replacement_route_retriggers_then_shows_only_the_latest_turn_on_fresh_start() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.handshake(HONDA).await;
            car.input(RouteStarted(A));
            car.input(TurnChanged(A, turn(SHOW, 800)));
            car.module(NAVI_RUNNING).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.maneuver(SHOW, 800).await;
            car.input(TurnChanged(A, turn(UPDATE, 600)));
            car.maneuver(UPDATE, 600).await;

            car.input(RouteStarted(B));
            car.module(NAVI_IDLE).await;
            car.module(NAVI_RUNNING).await;
            for distance in [400, 300, 200] {
                car.input(TurnChanged(B, turn(UPDATE, distance)));
                car.query().await;
            }
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.maneuver(SHOW, 200).await;
            advance(Duration::from_millis(1500)).await;
            car.query().await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn stale_start_releases_one_show_at_1500_ms_unless_stopped() {
    for stop in [false, true] {
        let host = Arc::<Host>::default();
        host.connect(|mut car| async move {
            car.waiting().await;
            advance(Duration::from_millis(1499)).await;
            car.query().await;
            if stop {
                car.send(HU_DATA_SUBSCRIBE_STOP, TBT).await;
                car.query().await;
            }
            advance(Duration::from_millis(1)).await;
            if stop {
                car.query().await;
                advance(Duration::from_millis(100)).await;
                car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            }
            car.maneuver(SHOW, 350).await;
            car.query().await;
        })
        .await;
        let writes = host.writes.lock().unwrap();
        let [(MODULE_STATUS, _), (MODULE_STATUS, running), (NEXT_TURN, show)] = writes.as_slice()
        else {
            panic!("unexpected navigation writes: {writes:?}");
        };
        assert_eq!(
            *show - *running,
            Duration::from_millis(if stop { 1600 } else { 1500 })
        );
    }
}

#[tokio::test(start_paused = true)]
async fn media_and_hide_bypass_the_wait_and_cleared_turns_never_replay() {
    for cancel in [TurnHidden(A), RouteEnded(A), SourceChanged] {
        Arc::<Host>::default()
            .connect(|mut car| async move {
                car.waiting().await;
                car.send(HU_DATA_SUBSCRIBE_START, &[8, 1, 18, 2, 8, 2])
                    .await;
                car.query().await;
                car.sink.playing(NowPlaying::Track(Track {
                    song: Some("Music".into()),
                    ..Default::default()
                }));
                car.expect(MEDIA_INFO).await;

                let ends_route = !matches!(cancel, TurnHidden(_));
                let replay_hide = matches!(cancel, RouteEnded(_));
                car.input(cancel);
                if ends_route {
                    car.module(NAVI_IDLE).await;
                    car.input(TurnChanged(A, turn(UPDATE, 100)));
                }
                car.hide().await;
                advance(Duration::from_millis(1500)).await;
                car.query().await;
                car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
                if replay_hide {
                    car.hide().await;
                }
                car.query().await;
                // Check the next actual driver output too. A replay queued
                // behind the query reply would otherwise escape at EOF.
                if ends_route {
                    car.input(RouteStarted(B));
                    car.module(NAVI_RUNNING).await;
                } else {
                    car.input(TurnChanged(A, turn(UPDATE, 80)));
                    car.maneuver(SHOW, 80).await;
                }
            })
            .await;
    }
}

#[tokio::test(start_paused = true)]
async fn pre_handshake_eof_and_reconnects_keep_navigation_connection_local() {
    let host = Arc::<Host>::default();
    host.connect(|car| async move {
        car.input(RouteStarted(A));
        yield_now().await;
    })
    .await;
    host.connect(|mut car| async move { car.waiting().await })
        .await;

    for channel in [MAZDA, "207721040"] {
        host.connect(|mut car| async move {
            car.handshake(channel).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
            for route in [A, B] {
                car.input(RouteStarted(route));
                car.module(NAVI_RUNNING).await;
                car.input(TurnChanged(route, turn(UPDATE, 250)));
                car.maneuver(UPDATE, 250).await;
                car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
                car.query().await;
            }
            advance(Duration::from_millis(1500)).await;
            car.query().await;
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn manual_honda_selection_overrides_the_reported_mazda_channel() {
    let mut host = Host::default();
    host.matcher.set_manual(Some("honda-20772104")).unwrap();
    Arc::new(host)
        .connect(|mut car| async move {
            car.handshake(MAZDA).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
            car.input(ModuleChanged(openlife_md::NavigationStatus::Running));
            car.input(RouteStarted(A));
            car.module(NAVI_IDLE).await;
            car.module(NAVI_RUNNING).await;
            car.input(TurnChanged(A, turn(UPDATE, 120)));
            car.query().await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.maneuver(SHOW, 120).await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn full_md_queue_resumes_once_without_a_second_ready_event() {
    full_queue(Pressure::Start).await;
}
#[tokio::test(start_paused = true)]
async fn cancellation_before_admission_replaces_the_queued_turn() {
    full_queue(Pressure::Cancel).await;
}
#[tokio::test(start_paused = true)]
async fn updates_before_admission_replace_the_queued_turn() {
    full_queue(Pressure::Update).await;
}
enum Pressure {
    Start,
    Cancel,
    Update,
}
async fn full_queue(case: Pressure) {
    use openlife_md::{NavigationCommand::SetModule, NavigationStatus::Idle};
    let host = Arc::<Host>::default();
    let ports = host.ports();
    let settings = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let md = session::run_transport(Multiplexed(device), &settings, None, &ports);
    tokio::pin!(md);
    timeout(Duration::from_secs(10), async {
        let mut car = tokio::select! {
            biased;
            result = &mut md => panic!("session ended before handshake: {result:?}"),
            car = async {
                let mut car = Car { pipe, nav: host.nav(), sink: ports.outlet.sink() };
                car.handshake(HONDA).await;
                if !matches!(case, Pressure::Start) {
                    car.input(RouteStarted(A));
                    car.module(NAVI_RUNNING).await;
                    car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
                    car.query().await;
                }
                car
            } => car,
        };
        // Do not poll MD while we saturate its real FIFO and run the driver.
        let control = host
            .active
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .control
            .clone();
        let receipts: Vec<_> = (0..8)
            .map(|_| control.try_submit(SetModule(Idle)).unwrap())
            .collect();
        assert!(matches!(
            control.try_submit(SetModule(Idle)),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_))
        ));
        if matches!(case, Pressure::Start) {
            car.input(RouteStarted(A));
            yield_now().await;
        }
        car.input(TurnChanged(A, turn(SHOW, 800)));
        yield_now().await;
        if matches!(case, Pressure::Cancel) {
            car.input(RouteEnded(A));
        } else {
            car.input(TurnChanged(A, turn(UPDATE, 100)));
        }
        yield_now().await;
        let peer = async move {
            for receipt in receipts {
                car.module(NAVI_IDLE).await;
                receipt.await.unwrap().unwrap();
            }
            match case {
                Pressure::Start => {
                    car.module(NAVI_RUNNING).await;
                    car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
                    car.maneuver(SHOW, 100).await;
                }
                Pressure::Cancel => {
                    car.module(NAVI_IDLE).await;
                    car.hide().await;
                }
                Pressure::Update => car.maneuver(SHOW, 100).await,
            }
            car.query().await;
        };
        let (result, ()) = tokio::join!(md, peer);
        result.unwrap();
        let connection = host.active.lock().unwrap().take().unwrap();
        connection.task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn dropping_the_last_handle_stops_the_driver_before_md_disconnects() {
    let host = Arc::<Host>::default();
    let ports = host.ports();
    let settings = Machine::default();
    let (device, _peer) = tokio::io::duplex(65536);
    tokio::select! {
        biased;
        result = session::run_transport(Multiplexed(device), &settings, None, &ports) =>
            panic!("unexpected disconnect: {result:?}"),
        () = async {
            let Connection { control, nav, task } = host.active.lock().unwrap().take().unwrap();
            nav.send(RouteStarted(A)).unwrap();
            yield_now().await;
            drop(nav);
            timeout(Duration::from_secs(1), task).await.unwrap().unwrap().unwrap();
            assert!(control.try_submit(openlife_md::NavigationCommand::SetModule(
                openlife_md::NavigationStatus::Idle
            )).is_ok());
        } => {}
    }
}

#[tokio::test(start_paused = true)]
async fn direct_mode_keeps_an_explicit_show_when_updates_coalesce() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.handshake(MAZDA).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
            car.input(RouteStarted(A));
            car.input(TurnChanged(A, turn(SHOW, 800)));
            car.input(TurnChanged(A, turn(UPDATE, 500)));
            car.module(NAVI_RUNNING).await;
            car.maneuver(SHOW, 500).await;
            car.input(TurnChanged(A, turn(UPDATE, 250)));
            car.maneuver(UPDATE, 250).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn changed_channel_releases_a_waiting_turn_without_another_event() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.waiting().await;
            car.statistics(MAZDA).await;
            car.maneuver(UPDATE, 350).await;
            advance(Duration::from_millis(1500)).await;
            car.query().await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_late_honda_match_retains_the_unsubscribed_maneuver_for_start() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.introduce().await;
            car.input(RouteStarted(A));
            car.module(NAVI_RUNNING).await;
            car.input(TurnChanged(A, turn(UPDATE, 125)));
            car.query().await;
            car.statistics(HONDA).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.maneuver(SHOW, 125).await;
            car.query().await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn start_before_statistics_recovers_first_show() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.introduce().await;
            car.input(RouteStarted(A));
            car.module(NAVI_RUNNING).await;
            car.input(TurnChanged(A, turn(UPDATE, 125)));
            car.query().await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
            car.statistics(HONDA).await;
            car.maneuver(SHOW, 125).await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn queued_cancellation_wins_at_the_deadline() {
    for cancel in [RouteEnded(A), TurnHidden(A)] {
        Arc::<Host>::default()
            .connect(|mut car| async move {
                car.waiting().await;
                advance(Duration::from_millis(1499)).await;
                car.input(TurnChanged(A, turn(UPDATE, 200)));
                let ended = matches!(cancel, RouteEnded(_));
                car.input(cancel);
                advance(Duration::from_millis(1)).await;
                if ended {
                    car.module(NAVI_IDLE).await;
                }
                car.hide().await;
            })
            .await;
    }
}

#[tokio::test(start_paused = true)]
async fn resubscribe_after_route_end_replays_hide() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.waiting().await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.maneuver(SHOW, 350).await;
            car.input(RouteEnded(A));
            car.module(NAVI_IDLE).await;
            car.hide().await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.hide().await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn late_match_does_not_repeat_an_applied_show() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.introduce().await;
            car.input(RouteStarted(A));
            car.module(NAVI_RUNNING).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
            car.input(TurnChanged(A, turn(SHOW, 125)));
            car.maneuver(SHOW, 125).await;
            car.statistics(HONDA).await;
            car.query().await;
            car.input(TurnChanged(A, turn(UPDATE, 90)));
            car.maneuver(UPDATE, 90).await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn late_match_restores_a_new_maneuver_on_the_same_route() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.introduce().await;
            car.input(RouteStarted(A));
            car.module(NAVI_RUNNING).await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
            car.input(TurnChanged(A, turn(SHOW, 125)));
            car.maneuver(SHOW, 125).await;
            car.send(HU_DATA_SUBSCRIBE_STOP, TBT).await;
            car.query().await;
            car.input(TurnChanged(A, turn(SHOW, 90)));
            car.query().await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.query().await;
            car.statistics(HONDA).await;
            car.maneuver(SHOW, 90).await;
        })
        .await;
}

impl Car {
    fn pcm(&self) {
        self.sink.navi(Navi::Pcm {
            timestamp_ms: 20,
            data: vec![1, 2],
        });
    }

    async fn speech(&mut self) {
        assert_eq!(
            self.expect(NAVI_TTS_INIT).await,
            proto::media_init(16_000, 1)
        );
        assert_eq!(self.expect(NAVI_TTS_DATA).await, [1, 2]);
    }

    async fn end_prompt(&mut self) {
        self.sink.navi(Navi::Ended);
        self.expect(NAVI_TTS_END).await;
        self.query().await;
    }
}

#[tokio::test(start_paused = true)]
async fn honda_waits_for_module_completion_before_init_but_keeps_processing_start() {
    Arc::new(Host {
        delayed: Some(MODULE_STATUS),
        ..Host::default()
    })
    .connect(|mut car| async move {
        car.handshake(HONDA).await;
        car.sink.navi(Navi::Format {
            rate: 16_000,
            channels: 1,
        });
        car.query().await;
        car.pcm();
        car.module(NAVI_RUNNING).await;
        car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
        car.query().await;
        advance(Duration::from_millis(799)).await;
        car.query().await;
        advance(Duration::from_millis(1)).await;
        car.speech().await;
        car.input(RouteStarted(A));
        car.input(TurnChanged(A, turn(UPDATE, 450)));
        car.maneuver(SHOW, 450).await;
        car.end_prompt().await;
        advance(Duration::from_millis(300)).await;
        car.query().await;
        car.input(RouteEnded(A));
        car.module(NAVI_IDLE).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_prompt_timeout_and_tail_are_separate_and_end_must_finish_first() {
    Arc::new(Host {
        delayed: Some(NAVI_TTS_END),
        ..Host::default()
    })
    .connect(|mut car| async move {
        car.handshake(HONDA).await;
        car.pcm();
        car.module(NAVI_RUNNING).await;
        car.speech().await;
        advance(Duration::from_millis(699)).await;
        car.query().await;
        advance(Duration::from_millis(1)).await;
        car.expect(NAVI_TTS_END).await;
        advance(Duration::from_millis(799)).await;
        car.query().await;
        advance(Duration::from_millis(1)).await;
        car.query().await;
        advance(Duration::from_millis(299)).await;
        car.query().await;
        advance(Duration::from_millis(1)).await;
        car.module(NAVI_IDLE).await;
        car.sink.navi(Navi::Ended);
        car.query().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn opening_prompt_tail_does_not_delay_hud_and_route_end_does_not_cut_speech() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.handshake(HONDA).await;
            car.pcm();
            car.module(NAVI_RUNNING).await;
            car.speech().await;
            car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
            car.end_prompt().await;
            advance(Duration::from_millis(250)).await;
            car.input(RouteStarted(A));
            car.input(TurnChanged(A, turn(UPDATE, 500)));
            car.maneuver(SHOW, 500).await;
            car.pcm();
            car.speech().await;
            car.input(RouteEnded(A));
            car.hide().await;
            advance(Duration::from_millis(100)).await;
            car.query().await;
            car.end_prompt().await;
            advance(Duration::from_millis(300)).await;
            car.module(NAVI_IDLE).await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn long_prompt_cannot_starve_a_new_route_or_a_replacement_after_show() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.handshake(HONDA).await;
            car.pcm();
            car.module(NAVI_RUNNING).await;
            car.speech().await;
            for _ in 0..10 {
                advance(Duration::from_millis(500)).await;
                car.pcm();
                car.expect(NAVI_TTS_DATA).await;
            }
            for route in [A, B] {
                car.input(RouteStarted(route));
                car.input(TurnChanged(route, turn(UPDATE, 200)));
                car.module(NAVI_IDLE).await;
                car.module(NAVI_RUNNING).await;
                car.send(HU_DATA_SUBSCRIBE_START, TBT).await;
                car.maneuver(SHOW, 200).await;
                car.pcm();
                car.expect(NAVI_TTS_DATA).await;
            }
            car.end_prompt().await;
            advance(Duration::from_millis(300)).await;
            car.query().await;
            car.input(RouteEnded(B));
            car.module(NAVI_IDLE).await;
            car.hide().await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn format_change_closes_one_player_and_the_next_cancels_its_tail() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.handshake(HONDA).await;
            car.pcm();
            car.module(NAVI_RUNNING).await;
            car.speech().await;
            car.sink.navi(Navi::Format {
                rate: 24_000,
                channels: 1,
            });
            car.expect(NAVI_TTS_END).await;
            car.pcm();
            assert_eq!(
                car.expect(NAVI_TTS_INIT).await,
                proto::media_init(24_000, 1)
            );
            car.expect(NAVI_TTS_DATA).await;
            advance(Duration::from_millis(300)).await;
            car.query().await;
            car.end_prompt().await;
            advance(Duration::from_millis(300)).await;
            car.module(NAVI_IDLE).await;
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn mazda_and_unknown_profiles_keep_ch4_independent() {
    for channel in [MAZDA, "unknown"] {
        let host = Arc::<Host>::default();
        host.connect(|mut car| async move {
            car.handshake(channel).await;
            car.pcm();
            car.speech().await;
            car.end_prompt().await;
            advance(Duration::from_millis(1000)).await;
            car.query().await;
        })
        .await;
        assert_eq!(
            host.writes.lock().unwrap().len(),
            1,
            "initial snapshot only"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn late_honda_match_waits_for_the_existing_route_write_before_speech() {
    Arc::new(Host {
        delayed: Some(MODULE_STATUS),
        ..Host::default()
    })
    .connect(|mut car| async move {
        car.introduce().await;
        car.input(RouteStarted(A));
        car.module(NAVI_RUNNING).await;
        car.statistics(HONDA).await;
        car.pcm();
        car.query().await;
        advance(Duration::from_millis(799)).await;
        car.query().await;
        advance(Duration::from_millis(1)).await;
        car.speech().await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn ending_and_replacing_a_route_in_one_batch_preserves_the_rise_deadline() {
    Arc::<Host>::default()
        .connect(|mut car| async move {
            car.waiting().await;
            advance(Duration::from_millis(1000)).await;
            car.input(RouteEnded(A));
            car.input(RouteStarted(B));
            car.input(TurnChanged(B, turn(UPDATE, 123)));
            car.query().await;
            advance(Duration::from_millis(499)).await;
            car.query().await;
            advance(Duration::from_millis(1)).await;
            car.maneuver(SHOW, 123).await;
        })
        .await;
}

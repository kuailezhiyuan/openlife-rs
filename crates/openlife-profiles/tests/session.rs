use openlife_md::{
    channels::ChannelEntry,
    frame,
    link::{Delegate, Event, Input, Location, Voice},
    machine::{Machine, ScreenOverride},
    proto,
    service::*,
    session, Command, HostCommand, HostNavigation, NextTurn, Ports, RouteId, SessionBehavior,
    SessionHandle, Subscriptions,
};
use openlife_profiles::ProfileBehavior;
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::DuplexStream, sync::mpsc};

struct Host;

impl Delegate for Host {
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        Box::new(ProfileBehavior::new(Subscriptions {
            navigation: true,
            media: false,
        }))
    }

    fn connected(&self, session: SessionHandle) {
        // MD releases queued navigation only after the initial module report.
        let hide = HostNavigation::TurnHidden(RouteId(1));
        session.try_send(HostCommand::Navigation(hide)).unwrap();
    }

    fn session(&self, _: bool) {}
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> ScreenOverride {
        ScreenOverride::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        ChannelEntry::default()
    }
}

impl Input for Host {
    fn press(&self, _: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        panic!("unexpected input")
    }
}

impl Location for Host {
    fn fix(&self, _: &str) {}
}

impl Voice for Host {
    fn mic(&self, _: &[u8]) {}
}

async fn send(hu: &mut DuplexStream, service: u32, body: &[u8]) {
    let channel = service >> 16;
    let message = frame::encode(channel, service, 0, body);
    frame::write_chunk(hu, channel, &message).await.unwrap();
}

async fn expect(hu: &mut DuplexStream, service: u32) -> Vec<u8> {
    let chunk = frame::read_chunk(hu).await.unwrap().unwrap();
    let message = frame::decode(chunk.channel, &chunk.body).unwrap();
    assert_eq!(message.service_type, service);
    message.body
}

#[tokio::test(start_paused = true)]
async fn navigation_subscribed_before_statistics_survives_repeated_channel_reports() {
    let ports = Ports {
        delegate: &Host,
        input: Arc::new(Host),
        location: Arc::new(Host),
        voice: Arc::new(Host),
        home: Default::default(),
        outlet: Default::default(),
        report: Default::default(),
    };
    let (device, mut hu) = tokio::io::duplex(4096);
    let replay = async move {
        send(&mut hu, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO] {
            expect(&mut hu, service).await;
        }

        let navigation = [8, 1, 18, 2, 8, 0];
        send(&mut hu, HU_DATA_SUBSCRIBE, &navigation).await;
        assert_eq!(
            expect(&mut hu, DATA_SUBSCRIBE_DONE).await,
            [8, 1, 18, 4, 8, 0, 16, 1]
        );
        send(&mut hu, HU_DATA_SUBSCRIBE_START, &navigation).await;
        send(&mut hu, HU_INFO, &[]).await;
        let mut stats = Vec::new();
        proto::put_str(&mut stats, 4, "20772104");
        for _ in 0..2 {
            send(&mut hu, HU_STATISTIC_INFO, &stats).await;
            assert_eq!(expect(&mut hu, MD_AUTHEN_RESULT).await, [8, 1]);
            expect(&mut hu, FEATURE_CONFIG_REQUEST).await;
            expect(&mut hu, CAR_DATA_SUBSCRIBE).await;
        }
        expect(&mut hu, MODULE_STATUS).await;
        let turn = NextTurn::decode_time(&expect(&mut hu, NEXT_TURN).await).unwrap();
        assert_eq!(turn.action, 3);
    };
    let machine = Machine::default();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(session::run(device, &machine, None, &ports), replay)
    })
    .await
    .expect("session replay timed out");
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn route_end_sends_stop_only_on_honda_20772104() {
    use HostNavigation::*;
    for (channel, exit) in [("20772104", 2), ("20772105", 0)] {
        replay(channel, |mut hu, session, _| async move {
            let route = RouteId(1);
            for end in [RouteEnded(route), SourceChanged] {
                for (event, state) in [(RouteStarted(route), 1), (end, exit)] {
                    session.try_send(HostCommand::Navigation(event)).unwrap();
                    assert_eq!(
                        expect(&mut hu, MODULE_STATUS).await,
                        proto::module_status(proto::NAVI_MODULE, state),
                        "channel {channel}"
                    );
                }
            }
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn honda_hides_and_stops_navigation_before_the_last_prompt_packet() {
    use openlife_md::{HostNavigation::*, Navi, TurnDetail};
    replay("20772104", |mut hu, session, host| async move {
        let route = RouteId(1);
        let nav = |event| session.try_send(HostCommand::Navigation(event)).unwrap();
        nav(RouteStarted(route));
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
        send(&mut hu, HU_DATA_SUBSCRIBE_START, &[8, 1, 18, 2, 8, 0]).await;
        for (action, road) in [(1, "人民路"), (2, "新街")] {
            nav(TurnChanged(
                route,
                NextTurn {
                    action: 2,
                    next_turn: 7,
                    road_name: road.into(),
                    total_distance: 100,
                    remaining_distance: 80,
                    detail: TurnDetail::TimeSeconds(5),
                },
            ));
            if action == 1 {
                assert_eq!(
                    expect(&mut hu, MODULE_STATUS).await,
                    proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
                );
                send(&mut hu, HU_DATA_SUBSCRIBE_START, &[8, 1, 18, 2, 8, 0]).await;
            }
            let card = NextTurn::decode_time(&expect(&mut hu, NEXT_TURN).await).unwrap();
            assert_eq!(card.action, action);
            assert_eq!(card.road_name, road);
        }
        // No host input: the session timer must refresh the last complete
        // card by itself. A START echo must not replay SHOW in between.
        let sent_at = tokio::time::Instant::now();
        let keepalive = NextTurn::decode_time(&expect(&mut hu, NEXT_TURN).await).unwrap();
        assert_eq!(sent_at.elapsed(), Duration::from_secs(2));
        assert_eq!(keepalive.action, 2);
        assert_eq!(keepalive.road_name, "新街");
        nav(TurnPending(route));
        let sink = host.outlet.sink();
        sink.navi(Navi::Pcm {
            timestamp_ms: 0,
            data: vec![1, 2],
        });
        expect(&mut hu, NAVI_TTS_INIT).await;
        expect(&mut hu, NAVI_TTS_DATA).await;
        nav(RouteEnded(route));
        let end = NextTurn::decode_time(&expect(&mut hu, NEXT_TURN).await).unwrap();
        assert_eq!(end.action, 3);
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(proto::NAVI_MODULE, 2)
        );
        sink.navi(Navi::Pcm {
            timestamp_ms: 20,
            data: vec![3, 4],
        });
        sink.navi(Navi::Ended);
        assert_eq!(expect(&mut hu, NAVI_TTS_DATA).await, [3, 4]);
        expect(&mut hu, NAVI_TTS_END).await;
        // Finishing Ch4 must not enqueue IDLE after the route's STOP.
        nav(RouteStarted(RouteId(2)));
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
    })
    .await;
}

struct CallModeBehavior(ProfileBehavior, openlife_md::CallMode);

impl SessionBehavior for CallModeBehavior {
    fn handshake(
        &mut self,
        event: openlife_md::HandshakeEvent<'_>,
    ) -> Vec<openlife_md::HandshakeStep> {
        self.0.handshake(event)
    }
    fn subscriptions(&self) -> Subscriptions {
        self.0.subscriptions()
    }
    fn tts_requires_navi(&self) -> bool {
        self.0.tts_requires_navi()
    }
    fn accept_input(&mut self, now: std::time::Instant, event: &openlife_md::InputEvent) -> bool {
        self.0.accept_input(now, event)
    }
    fn module_command(&self, control: openlife_md::ModuleControl) -> Option<Command> {
        self.0.module_command(control)
    }
    fn accept_module_command(&mut self, now: std::time::Instant, command: Command) -> bool {
        self.0.accept_module_command(now, command)
    }
    fn vr_running_reported(&mut self, now: std::time::Instant) {
        self.0.vr_running_reported(now);
    }
    fn feature_configs(&mut self, configs: &[(String, i32)]) {
        self.0.feature_configs(configs);
    }
    fn carlife_music(&self) -> bool {
        self.0.carlife_music()
    }
    fn media_max_age(&self) -> Option<Duration> {
        self.0.media_max_age()
    }
    fn call_mode(&self) -> openlife_md::CallMode {
        self.1
    }
    fn call_changed(&mut self, mode: Option<openlife_md::CallMode>) {
        self.0.call_changed(mode);
    }
    fn assistant(
        &mut self,
        command: openlife_md::AssistantCommand,
    ) -> Vec<openlife_md::AudioCommand> {
        self.0.assistant(command)
    }
    fn fixed_video_size(&self) -> Option<openlife_md::machine::Size> {
        self.0.fixed_video_size()
    }
    fn video_pause_keepalive(&self) -> Option<Duration> {
        self.0.video_pause_keepalive()
    }
    fn recover_video_on_foreground(&self) -> bool {
        self.0.recover_video_on_foreground()
    }
    fn max_video_frame_bytes(&self) -> Option<usize> {
        self.0.max_video_frame_bytes()
    }
    fn video_queue_limits(&self) -> Option<openlife_md::VideoQueueLimits> {
        self.0.video_queue_limits()
    }
    fn filters_media(&self) -> bool {
        self.0.filters_media()
    }
    fn filter_media(&mut self, track: &mut openlife_md::Track, art: &mut Option<Vec<u8>>) {
        self.0.filter_media(track, art);
    }
    fn on_event(
        &mut self,
        now: std::time::Instant,
        event: openlife_md::SessionEvent,
    ) -> Vec<openlife_md::SessionAction> {
        self.0.on_event(now, event)
    }
    fn next_deadline(&self) -> Option<std::time::Instant> {
        self.0.next_deadline()
    }
}

struct AudioHost {
    connected: mpsc::UnboundedSender<SessionHandle>,
    outlet: Arc<openlife_md::outlet::Outlet>,
    bluetooth: bool,
    call_mode: Option<openlife_md::CallMode>,
    events: Mutex<Vec<Event>>,
    releases: Mutex<usize>,
    report: Arc<openlife_md::report::Report>,
    presses: Mutex<Vec<Command>>,
    mic: Mutex<Vec<u8>>,
}

impl Delegate for AudioHost {
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        let base = if self.bluetooth {
            ProfileBehavior::new(Default::default()).with_bluetooth_music()
        } else {
            ProfileBehavior::new(Subscriptions {
                navigation: true,
                media: false,
            })
        };
        match self.call_mode {
            Some(mode) => Box::new(CallModeBehavior(base, mode)),
            None => Box::new(base),
        }
    }
    fn connected(&self, session: SessionHandle) {
        self.connected.send(session).unwrap();
    }
    fn voice_released(&self) {
        *self.releases.lock().unwrap() += 1;
    }
    fn event(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
    fn session(&self, _: bool) {}
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> ScreenOverride {
        ScreenOverride::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        ChannelEntry::default()
    }
}

impl Input for AudioHost {
    fn press(&self, command: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        self.presses.lock().unwrap().push(command);
        Box::pin(async { Ok(()) })
    }
}

impl Voice for AudioHost {
    fn mic(&self, pcm: &[u8]) {
        self.mic.lock().unwrap().extend(pcm);
    }
}

async fn replay_call<F: Future<Output = ()>>(
    channel: &str,
    call_mode: openlife_md::CallMode,
    drive: impl FnOnce(DuplexStream, SessionHandle, Arc<AudioHost>) -> F,
) {
    replay_host(false, Some(call_mode), |mut hu, session, host| async move {
        identify(&mut hu, channel).await;
        expect(&mut hu, MODULE_STATUS).await;
        drive(hu, session, host).await;
    })
    .await;
}

async fn replay<F: Future<Output = ()>>(
    channel: &str,
    drive: impl FnOnce(DuplexStream, SessionHandle, Arc<AudioHost>) -> F,
) {
    replay_audio(false, |mut hu, session, host| async move {
        identify(&mut hu, channel).await;
        expect(&mut hu, MODULE_STATUS).await;
        drive(hu, session, host).await;
    })
    .await;
}

async fn identify(hu: &mut DuplexStream, channel: &str) {
    let mut stats = Vec::new();
    proto::put_str(&mut stats, 4, channel);
    send(hu, HU_STATISTIC_INFO, &stats).await;
    for service in [MD_AUTHEN_RESULT, FEATURE_CONFIG_REQUEST, CAR_DATA_SUBSCRIBE] {
        expect(hu, service).await;
    }
}

async fn sync_input(hu: &mut DuplexStream) {
    send(hu, HU_GO_TO_FOREGROUND, &[]).await;
    expect(hu, GO_TO_FOREGROUND_RESPONSE).await;
}

async fn replay_audio<F: Future<Output = ()>>(
    bluetooth: bool,
    drive: impl FnOnce(DuplexStream, SessionHandle, Arc<AudioHost>) -> F,
) {
    replay_host(bluetooth, None, drive).await;
}

async fn replay_host<F: Future<Output = ()>>(
    bluetooth: bool,
    call_mode: Option<openlife_md::CallMode>,
    drive: impl FnOnce(DuplexStream, SessionHandle, Arc<AudioHost>) -> F,
) {
    let (connected, mut handles) = mpsc::unbounded_channel();
    let host = Arc::new(AudioHost {
        connected,
        outlet: Default::default(),
        bluetooth,
        call_mode,
        events: Mutex::default(),
        releases: Mutex::default(),
        report: Default::default(),
        presses: Mutex::default(),
        mic: Mutex::default(),
    });
    let ports = Ports {
        delegate: &*host,
        input: host.clone(),
        location: Arc::new(Host),
        voice: host.clone(),
        home: Default::default(),
        outlet: host.outlet.clone(),
        report: host.report.clone(),
    };
    let (device, mut hu) = tokio::io::duplex(4096);
    let peer = async {
        send(&mut hu, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO] {
            expect(&mut hu, service).await;
        }
        drive(hu, handles.recv().await.unwrap(), host.clone()).await;
    };
    let machine = Machine::default();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(session::run(device, &machine, None, &ports), peer)
    })
    .await
    .expect("audio replay timed out");
    result.unwrap();
}

#[path = "session/calls.rs"]
mod calls;

#[path = "session/music.rs"]
mod music;

#[path = "session/siri.rs"]
mod siri;

#[path = "session/video.rs"]
mod video;

#[derive(Default)]
struct TouchLog(std::sync::Mutex<Vec<bool>>);

impl Input for TouchLog {
    fn press(&self, command: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let Command::Touch([primary, _]) = command else {
            panic!("unexpected {command:?}")
        };
        assert_eq!((primary.x, primary.y), (247, 47));
        self.0.lock().unwrap().push(primary.down);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test(start_paused = true)]
async fn replay_civic_down_down_up_before_and_after_identification() {
    let log = Arc::new(TouchLog::default());
    let ports = Ports {
        delegate: &Host,
        input: log.clone(),
        location: Arc::new(Host),
        voice: Arc::new(Host),
        home: Default::default(),
        outlet: Default::default(),
        report: Default::default(),
    };
    let (device, mut hu) = tokio::io::duplex(4096);
    let replay = async move {
        send(&mut hu, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO] {
            expect(&mut hu, service).await;
        }
        for identified in [false, true] {
            if identified {
                let mut stats = Vec::new();
                proto::put_str(&mut stats, 4, "20772104");
                send(&mut hu, HU_STATISTIC_INFO, &stats).await;
                for service in [MD_AUTHEN_RESULT, FEATURE_CONFIG_REQUEST, CAR_DATA_SUBSCRIBE] {
                    expect(&mut hu, service).await;
                }
            }
            // Both DOWNs in the field capture arrived at the same millisecond.
            for action in [0, 0, 1] {
                send(&mut hu, TOUCH_ACTION, &[8, action, 16, 0xf7, 1, 24, 47]).await;
            }
        }
        expect(&mut hu, MODULE_STATUS).await;
    };
    let machine = Machine::default();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(session::run(device, &machine, None, &ports), replay)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(*log.0.lock().unwrap(), [true, true, false, true, false]);
}

use openlife_md::{
    channels::ChannelEntry,
    frame,
    link::{Delegate, Event, Input, Location, Voice},
    machine::{Machine, ScreenOverride},
    proto,
    service::*,
    session,
    wire::{self, Message as _},
    Command, HostCommand, HostNavigation, NextTurn, Ports, RouteId, SessionBehavior, SessionHandle,
    Subscriptions,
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
        let stats = statistics("20772104");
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
async fn route_exit_reports_idle_on_honda_and_generic_units() {
    use HostNavigation::*;
    for channel in ["20772104", "20772105"] {
        replay(channel, |mut hu, session, _| async move {
            let route = RouteId(1);
            for end in [RouteEnded(route), SourceChanged] {
                for (event, state) in [
                    (RouteStarted(route), proto::NAVI_RUNNING),
                    (end, proto::NAVI_IDLE),
                ] {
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
async fn honda_hides_and_releases_navigation_before_the_last_prompt_packet() {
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
        // A quiet HUD must not queue another card before the control response.
        tokio::time::advance(Duration::from_millis(2200)).await;
        sync_input(&mut hu).await;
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
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_IDLE)
        );
        sink.navi(Navi::Pcm {
            timestamp_ms: 20,
            data: vec![3, 4],
        });
        sink.navi(Navi::Ended);
        assert_eq!(expect(&mut hu, NAVI_TTS_DATA).await, [3, 4]);
        expect(&mut hu, NAVI_TTS_END).await;
        // Finishing Ch4 must not enqueue another IDLE.
        nav(RouteStarted(RouteId(2)));
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
        );
    })
    .await;
}

struct AudioSettings {
    assistant: Option<openlife_md::AssistantMode>,
    call: Option<openlife_md::CallMode>,
}

struct AudioHost {
    connected: mpsc::UnboundedSender<SessionHandle>,
    outlet: Arc<openlife_md::outlet::Outlet>,
    bluetooth: bool,
    audio: Arc<Mutex<AudioSettings>>,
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
        let settings = self.audio.clone();
        Box::new(base.with_audio_config(move |audio| {
            let settings = settings.lock().unwrap();
            if let Some(mode) = settings.assistant {
                audio.assistant = mode;
            }
            if let Some(mode) = settings.call {
                audio.call = mode;
            }
        }))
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

fn statistics(channel: &str) -> Vec<u8> {
    wire::StatisticsInfo {
        channel: channel.into(),
        ..Default::default()
    }
    .encode_to_vec()
}

async fn identify(hu: &mut DuplexStream, channel: &str) {
    send(hu, HU_STATISTIC_INFO, &statistics(channel)).await;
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
    replay_host_result(bluetooth, call_mode, drive)
        .await
        .unwrap();
}

async fn replay_host_result<F: Future<Output = ()>>(
    bluetooth: bool,
    call_mode: Option<openlife_md::CallMode>,
    drive: impl FnOnce(DuplexStream, SessionHandle, Arc<AudioHost>) -> F,
) -> Result<(), String> {
    let (connected, mut handles) = mpsc::unbounded_channel();
    let host = Arc::new(AudioHost {
        connected,
        outlet: Default::default(),
        bluetooth,
        audio: Arc::new(Mutex::new(AudioSettings {
            assistant: None,
            call: call_mode,
        })),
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
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(session::run(device, &machine, None, &ports), peer)
    })
    .await
    .expect("audio replay timed out");
    result.map_err(|e| e.to_string())
}

#[path = "session/calls.rs"]
mod calls;

#[path = "session/music.rs"]
mod music;

#[tokio::test(start_paused = true)]
async fn cached_channel_avoids_second_reconnect_after_mismatch() {
    struct CachingHost {
        cached: Mutex<Option<String>>,
    }

    impl Delegate for CachingHost {
        fn behavior(&self) -> Box<dyn SessionBehavior> {
            let hint = self.cached.lock().unwrap().clone();
            Box::new(
                ProfileBehavior::new(Subscriptions::default()).with_cached_channel(hint.as_deref()),
            )
        }

        fn session(&self, _: bool) {}
        fn screen_named(&self, _: u32, _: u32, _: u32) {}
        fn channel_id(&self, channel: Option<&str>) {
            *self.cached.lock().unwrap() = channel.map(str::to_owned);
        }
        fn screen_chosen(&self) -> ScreenOverride {
            ScreenOverride::default()
        }
        fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
            ChannelEntry::default()
        }
    }

    let host = CachingHost {
        cached: Mutex::new(None),
    };
    let ports = Ports {
        delegate: &host,
        input: Arc::new(Host),
        location: Arc::new(Host),
        voice: Arc::new(Host),
        home: Default::default(),
        outlet: Default::default(),
        report: Default::default(),
    };
    let machine = Machine::default();

    // Connection 1: no cache, HU reports 20772104 after Ready -> mismatch error, cache saved.
    let (device, mut hu) = tokio::io::duplex(4096);
    let peer = async move {
        send(&mut hu, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO, MODULE_STATUS] {
            expect(&mut hu, service).await;
        }
        identify(&mut hu, "20772104").await;
    };
    let (result, ()) = tokio::join!(session::run(device, &machine, None, &ports), peer);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("profile mismatch after Ready"));
    assert_eq!(host.cached.lock().unwrap().as_deref(), Some("20772104"));

    // Connection 2: cached 20772104 matches late HU report -> stays up cleanly.
    let (device, mut hu) = tokio::io::duplex(4096);
    let peer = async move {
        send(&mut hu, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO, MODULE_STATUS] {
            expect(&mut hu, service).await;
        }
        identify(&mut hu, "20772104").await;
        sync_input(&mut hu).await;
    };
    let (result, ()) = tokio::join!(session::run(device, &machine, None, &ports), peer);
    result.unwrap();
}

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
                identify(&mut hu, "20772104").await;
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

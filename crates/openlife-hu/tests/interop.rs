//! Both production session loops, with only the display and phone app substituted.
use openlife_hu::{Command, Config, Event};
use openlife_md::{
    channels::ChannelEntry,
    link::{Delegate, Input, Location, Voice},
    machine::{Machine, ScreenOverride},
    outlet::Outlet,
    report::Report,
    session::run_transport,
    Ports,
};
use openlife_proto::{
    input::KEY_BACK,
    proto,
    service::*,
    transport::{Multiplexed, Transport},
    Command as Press, InputEvent, Media, Message,
};
use std::{
    future::Future,
    io,
    net::Ipv4Addr,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, Notify},
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(5);
// A single 1280x720 Annex B IDR generated with libx264 from lavfi color=green.
const FRAME: &[u8] = include_bytes!("fixtures/green.h264");

struct Phone {
    keys: mpsc::UnboundedSender<Press>,
    sessions: Mutex<Vec<bool>>,
}

impl Input for Phone {
    fn press(&self, command: Press) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        self.keys.send(command).unwrap();
        Box::pin(async { Ok(()) })
    }
}
impl Voice for Phone {
    fn mic(&self, _: &[u8]) {}
}
impl Location for Phone {
    fn fix(&self, _: &str) {}
}
impl Delegate for Phone {
    fn session(&self, up: bool) {
        self.sessions.lock().unwrap().push(up);
    }
    fn screen_named(&self, width: u32, height: u32, fps: u32) {
        assert_eq!((width, height, fps), (1280, 720, 30));
    }
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> ScreenOverride {
        ScreenOverride::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        ChannelEntry::default()
    }
}

async fn wait_encoding(report: &Report, expected: bool) {
    loop {
        let mut active = false;
        report.with(|s| active = s.carlife.encoding);
        if active == expected {
            return;
        }
        tokio::task::yield_now().await;
    }
}

async fn exercise(
    md: impl Transport,
    hu: impl Transport,
    version: (i32, i32),
    outlet: Arc<Outlet>,
) {
    let (keys, mut pressed) = mpsc::unbounded_channel();
    let phone = Arc::new(Phone {
        keys,
        sessions: Mutex::default(),
    });
    let sink = outlet.sink();
    sink.stream(true);
    let ports = Ports {
        input: phone.clone(),
        delegate: phone.as_ref(),
        location: phone.clone(),
        voice: phone.clone(),
        home: Arc::new(Notify::new()),
        report: Arc::new(Report::new()),
        outlet,
    };
    let machine = Machine::default();
    let config = Config {
        version,
        features: &[("CONTENT_ENCRYPTION", 0)],
        ..Config::default()
    };
    let requested = config.video;
    let (commands, receiver) = mpsc::channel(4);
    let (events, mut received) = mpsc::unbounded_channel();
    let head_unit = openlife_hu::run(hu, config, receiver, move |event| {
        events.send(event).unwrap()
    });
    let report = &ports.report;
    let name = &machine.name;
    let driver = async move {
        let Some(Event::Ready { mobile, video }) = received.recv().await else {
            panic!("expected negotiated video")
        };
        assert_eq!(video, requested);
        assert_eq!(&mobile.device.brand, name);
        assert_eq!(pressed.recv().await, Some(Press::KeyFrame));
        report.with(|s| {
            let state = &s.carlife;
            assert_eq!(state.protocol, Some(version));
            assert_eq!(state.accepted, Some(true));
            assert_eq!(state.channel_legal, Some(true));
            assert_eq!(state.features, [("CONTENT_ENCRYPTION".to_owned(), 0)]);
        });
        sink.video(FRAME.to_vec(), true);
        let Some(Event::Video { data, .. }) = received.recv().await else {
            panic!("expected first frame")
        };
        assert_eq!(data, FRAME);
        commands
            .send(Command::Input(InputEvent::Key(KEY_BACK)))
            .await
            .unwrap();
        assert_eq!(pressed.recv().await, Some(Press::Back));
        sink.media(Media::Format {
            rate: 44100,
            channels: 2,
        });
        sink.media(Media::Pcm {
            timestamp_ms: 123,
            data: vec![1, 2, 3, 4],
        });
        for (service_type, body, timestamp) in [
            (MEDIA_INIT, proto::media_init(44100, 2), 0),
            (MEDIA_STOP, vec![], 0),
            (MEDIA_INIT, proto::media_init(44100, 2), 0),
            (MEDIA_DATA, vec![1, 2, 3, 4], 123),
        ] {
            let Some(Event::Audio(message)) = received.recv().await else {
                panic!("expected media")
            };
            assert_eq!(
                message,
                Message {
                    service_type,
                    body,
                    timestamp_ms: Some(timestamp)
                }
            );
        }
        commands.send(Command::Pause).await.unwrap();
        wait_encoding(report, false).await;
        sink.video(vec![0xff], false);
        commands.send(Command::Resume).await.unwrap();
        wait_encoding(report, true).await;
        sink.video(FRAME.to_vec(), true);
        let Some(Event::Video { data, .. }) = received.recv().await else {
            panic!("expected resumed frame")
        };
        assert_eq!(data, FRAME);
        drop(commands);
    };
    let (md_result, hu_result, ()) =
        tokio::join!(run_transport(md, &machine, None, &ports), head_unit, driver);
    md_result.unwrap();
    hu_result.unwrap();
    assert_eq!(*phone.sessions.lock().unwrap(), [true, false]);
    assert!(!ports.report.session_up());
}

#[tokio::test]
async fn memory_video_audio_input_and_reconnect() {
    timeout(LIMIT, async {
        let outlet = Arc::new(Outlet::new());
        for version in [(2, 0), (4, 2)] {
            let (md, hu) = tokio::io::duplex(64);
            exercise(Multiplexed(md), Multiplexed(hu), version, outlet.clone()).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tcp_video_audio_and_input() {
    timeout(LIMIT, async {
        let listeners = openlife_tcp::Listeners::bind(openlife_tcp::addresses(
            Ipv4Addr::LOCALHOST.into(),
            [0; 7],
        ))
        .await
        .unwrap();
        let addresses = listeners.local_addresses().unwrap();
        let (md, hu) = tokio::try_join!(
            listeners.accept(LIMIT),
            openlife_tcp::connect(addresses, LIMIT)
        )
        .unwrap();
        exercise(md, hu, (3, 0), Arc::new(Outlet::new())).await;
    })
    .await
    .unwrap();
}

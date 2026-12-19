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
    handle: Mutex<Option<openlife_md::SessionHandle>>,
    startup: Option<Arc<openlife_md::outlet::Sink>>,
}

impl Phone {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Press>) {
        let (keys, pressed) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                keys,
                sessions: Mutex::default(),
                handle: Mutex::default(),
                startup: None,
            }),
            pressed,
        )
    }

    fn ports(self: &Arc<Self>, outlet: Arc<Outlet>) -> Ports<'_> {
        Ports {
            input: self.clone(),
            delegate: self.as_ref(),
            location: self.clone(),
            voice: self.clone(),
            home: Arc::new(Notify::new()),
            report: Arc::new(Report::new()),
            outlet,
        }
    }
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
    fn connected(&self, handle: openlife_md::SessionHandle) {
        *self.handle.lock().unwrap() = Some(handle);
    }

    fn session(&self, up: bool) {
        self.sessions.lock().unwrap().push(up);
        if let (true, Some(sink)) = (up, &self.startup) {
            sink.media(Media::Format {
                rate: 44100,
                channels: 2,
            });
            // One format and seven PCM blocks fill the MD media backlog.
            for n in 0..7 {
                sink.media(Media::Pcm {
                    timestamp_ms: n,
                    data: vec![n as u8; 4],
                });
            }
        }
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
    let (phone, mut pressed) = Phone::new();
    let ports = phone.ports(outlet);
    let sink = ports.outlet.sink();
    sink.stream(true);
    let machine = Machine::default();
    const FEATURES: &[(&str, i32)] = &[
        ("CONTENT_ENCRYPTION", 0),
        ("VOICE_MIC", 0),
        ("TEST_FEATURE", 0),
    ];
    let config = Config {
        version,
        features: FEATURES.iter().map(|&(k, v)| (k.into(), v)).collect(),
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
            assert!(state
                .features
                .iter()
                .map(|(name, value)| (name.as_str(), *value))
                .eq(FEATURES.iter().copied()));
        });
        sink.video(FRAME.to_vec(), true);
        let data = loop {
            match received.recv().await {
                Some(Event::Control(_)) => continue,
                Some(Event::Video { data, .. }) => break data,
                _ => panic!("expected first frame"),
            }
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
            let message = loop {
                match received.recv().await {
                    Some(Event::Control(_)) => continue,
                    Some(Event::Audio(message)) => break message,
                    _ => panic!("expected media"),
                }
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
        let data = loop {
            match received.recv().await {
                Some(Event::Control(_)) => continue,
                Some(Event::Video { data, .. }) => break data,
                _ => panic!("expected resumed frame"),
            }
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
            let (md, hu) = tokio::io::duplex(8);
            exercise(Multiplexed(md), Multiplexed(hu), version, outlet.clone()).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tcp_video_audio_and_input() {
    timeout(LIMIT, async {
        let (md, hu) = tcp_pair().await;
        exercise(md, hu, (3, 0), Arc::new(Outlet::new())).await;
    })
    .await
    .unwrap();
}

/// Run only with an explicitly selected local copy of HeadSwap's pc-headunit.
#[tokio::test]
#[ignore = "requires HEADSWAP_HU pointing to carlife_hu.py and seven free localhost ports"]
async fn headswap_honda_against_openlife_md() {
    let script = std::env::var_os("HEADSWAP_HU").expect("set HEADSWAP_HU to carlife_hu.py");
    let listener =
        openlife_tcp::Listeners::bind(openlife_tcp::default_addresses(Ipv4Addr::LOCALHOST.into()))
            .await
            .unwrap();
    let output = std::env::temp_dir().join(format!("openlife-headswap-{}", std::process::id()));
    std::fs::create_dir(&output).unwrap();
    let mut child = std::process::Command::new("python3")
        .arg(script)
        .args([
            "--transport",
            "tcp6",
            "--extra-data-socket",
            "--size",
            "1280x720",
            "--duration",
            "17",
            "--touch-test",
            "--pause-cycles",
            "1",
            "--pause-every",
            "3",
            "--pause-for",
            "1",
            "--out",
        ])
        .arg(&output)
        .spawn()
        .unwrap();
    let (phone, mut pressed) = Phone::new();
    let ports = phone.ports(Arc::new(Outlet::new()));
    let sink = ports.outlet.sink();
    sink.stream(true);
    let device = timeout(LIMIT, listener.accept(LIMIT))
        .await
        .unwrap()
        .unwrap();
    let machine = Machine::default();
    let mut clock = tokio::time::interval(Duration::from_millis(100));
    let mut touch = Vec::new();
    timeout(Duration::from_secs(22), async {
        let run = run_transport(device, &machine, None, &ports);
        tokio::pin!(run);
        loop {
            tokio::select! {
                result = &mut run => break result.unwrap(),
                _ = clock.tick() => sink.video(FRAME.to_vec(), true),
                Some(Press::Touch(points)) = pressed.recv() => touch.push(points[0].down),
            }
        }
    })
    .await
    .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(touch, [true, false]);
    let log = std::fs::read_to_string(output.join("carlife_hu.log")).unwrap();
    assert!(log.contains("auth: AUTH OK"));
    assert!(
        log.contains("pause #1: paused_frames=0, start->first_frame=")
            && log.contains("after START")
    );
    let video = std::fs::read(output.join("carlife_video.h264")).unwrap();
    assert!(!video.is_empty() && video.chunks(FRAME.len()).all(|frame| frame == FRAME));
    println!("HeadSwap capture: {}", output.display());
}

async fn tcp_pair() -> (impl Transport, impl Transport) {
    let listeners =
        openlife_tcp::Listeners::bind(openlife_tcp::addresses(Ipv4Addr::LOCALHOST.into(), [0; 7]))
            .await
            .unwrap();
    let addresses = listeners.local_addresses().unwrap();
    tokio::try_join!(
        listeners.accept(LIMIT),
        openlife_tcp::connect(addresses, LIMIT)
    )
    .unwrap()
}

#[tokio::test]
async fn startup_audio_does_not_block_handshake() {
    timeout(LIMIT, async {
        let (md, hu) = tokio::io::duplex(8);
        startup_audio(Multiplexed(md), Multiplexed(hu)).await;
        let (md, hu) = tcp_pair().await;
        startup_audio(md, hu).await;
    })
    .await
    .unwrap();
}

async fn startup_audio(md: impl Transport, hu: impl Transport) {
    let (mut phone, _pressed) = Phone::new();
    let outlet = Arc::new(Outlet::new());
    Arc::get_mut(&mut phone).unwrap().startup = Some(outlet.sink());
    let ports = phone.ports(outlet);
    let machine = Machine::default();
    let (commands, rx) = mpsc::channel(1);
    let mut commands = Some(commands);
    let mut audio = vec![];
    let mut ready = false;
    let hu = openlife_hu::run(hu, Config::default(), rx, |event| {
        match event {
            Event::Ready { .. } => ready = true,
            Event::Audio(msg) => audio.push(msg.service_type),
            Event::Video { .. } => panic!("unexpected video"),
            Event::Control(_) => {}
        }
        if ready && audio.len() == 10 {
            commands.take();
        }
    });
    let (a, b) = tokio::join!(run_transport(md, &machine, None, &ports), hu);
    a.unwrap();
    b.unwrap();
    assert!(ready);
    assert_eq!(&audio[..3], &[MEDIA_INIT, MEDIA_STOP, MEDIA_INIT]);
    assert_eq!(&audio[3..], &[MEDIA_DATA; 7]);
}

#[tokio::test]
async fn tcp_native_prompt_and_timed_microphone_share_one_handshake() {
    use openlife_proto::{
        frame,
        transport::{Receiver, Sender},
        Chunk,
    };
    timeout(LIMIT, async {
        let (md, hu) = tcp_pair().await;
        let (phone, _keys) = Phone::new();
        let ports = phone.ports(Arc::new(Outlet::new()));
        let machine = Machine::default();
        let (commands, rx) = mpsc::channel(1);
        let (events, mut received) = mpsc::unbounded_channel();
        let head_unit = openlife_hu::run(hu, Config::default(), rx, move |event| {
            events.send(event).unwrap()
        });
        let driver = async {
            wait_control(&mut received, MODULE_STATUS).await;
            let handle = phone.handle.lock().unwrap().clone().unwrap();
            let mut native = handle.acquire_native().await.unwrap();
            let (rx, tx) = native.io();
            tx.send_confirmed(Chunk {
                channel: frame::TTS,
                body: frame::encode(frame::TTS, NAVI_TTS_DATA, 514, &[3, 4]),
            })
            .await
            .unwrap();
            loop {
                if let Event::Audio(m) = received.recv().await.unwrap() {
                    assert_eq!(
                        (m.service_type, m.timestamp_ms, m.body),
                        (NAVI_TTS_DATA, Some(514), vec![3, 4])
                    );
                    break;
                }
            }
            tx.send_confirmed(Chunk {
                channel: frame::CMD,
                body: frame::encode(frame::CMD, MIC_RECOG_START, 0, &[]),
            })
            .await
            .unwrap();
            wait_control(&mut received, MIC_RECOG_START).await;
            let mic = Chunk {
                channel: frame::VR,
                body: frame::encode(frame::VR, VR_MIC_DATA, 291, &[9, 8]),
            };
            commands.send(Command::RawFrame(mic.clone())).await.unwrap();
            let data = rx.recv().await.unwrap().unwrap();
            assert_eq!((data.channel, data.body), (mic.channel, mic.body));
            native.release().await.unwrap();
            // Independent TCP lanes need not arrive in local confirmation order.
            let mut reset = vec![
                MIC_RECORD_END,
                VR_STOP,
                NAVI_TTS_END,
                MEDIA_STOP,
                VR_MODULE_STATUS,
                MODULE_STATUS,
            ];
            while !reset.is_empty() {
                let msg = match received.recv().await.unwrap() {
                    Event::Audio(m) | Event::Control(m) => m,
                    event => panic!("unexpected event during reset: {event:?}"),
                };
                if msg.service_type == MODULE_STATUS {
                    assert_eq!(msg.body, proto::modules_at_rest());
                }
                let index = reset
                    .iter()
                    .position(|s| *s == msg.service_type)
                    .expect("one of each reset frame");
                reset.swap_remove(index);
            }
            drop(commands);
        };
        let (mobile, car, ()) =
            tokio::join!(run_transport(md, &machine, None, &ports), head_unit, driver);
        mobile.unwrap();
        car.unwrap();
        assert_eq!(*phone.sessions.lock().unwrap(), [true, false]);
    })
    .await
    .unwrap();
}

async fn wait_control(events: &mut mpsc::UnboundedReceiver<Event>, service: u32) {
    loop {
        if matches!(events.recv().await.unwrap(), Event::Control(m) if m.service_type == service) {
            return;
        }
    }
}

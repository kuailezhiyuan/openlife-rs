use super::*;
use openlife_md::{channels::Preset, machine::Size, proto::VideoEncoderInfo};
use tokio::sync::mpsc;
use tokio::time::Instant;

struct Presses(mpsc::UnboundedSender<Instant>);

impl Input for Presses {
    fn press(&self, command: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        assert_eq!(command, Command::KeyFrame);
        self.0.send(Instant::now()).unwrap();
        Box::pin(async { Ok(()) })
    }
}

fn picture(bytes: usize, idr: bool) -> Vec<u8> {
    let mut body = vec![0x88; bytes];
    if idr {
        body[..15].copy_from_slice(&[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65]);
    } else {
        body[..5].copy_from_slice(&[0, 0, 0, 1, 0x41]);
    }
    body
}

async fn introduce(hu: &mut DuplexStream, major: u8, channel: &str) {
    send(hu, HU_PROTOCOL_VERSION, &[8, major, 16, 0]).await;
    for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO] {
        expect(hu, service).await;
    }
    identify(hu, channel).await;
    expect(hu, MODULE_STATUS).await;
}

async fn identify(hu: &mut DuplexStream, channel: &str) {
    let mut stats = Vec::new();
    proto::put_str(&mut stats, 4, channel);
    send(hu, HU_STATISTIC_INFO, &stats).await;
    for service in [MD_AUTHEN_RESULT, FEATURE_CONFIG_REQUEST, CAR_DATA_SUBSCRIBE] {
        expect(hu, service).await;
    }
}

async fn start(hu: &mut DuplexStream, channel: &str) {
    introduce(hu, 2, channel).await;
    send(hu, HU_VIDEO_ENCODER_INIT, &[]).await;
    expect(hu, VIDEO_ENCODER_INIT_DONE).await;
    expect(hu, FOREGROUND).await;
    send(hu, HU_VIDEO_ENCODER_START, &[]).await;
}

fn ports(delegate: &dyn Delegate, input: Arc<dyn Input>) -> Ports<'_> {
    Ports {
        delegate,
        input,
        location: Arc::new(Host),
        voice: Arc::new(Host),
        home: Default::default(),
        outlet: Default::default(),
        report: Default::default(),
    }
}

async fn replay(ports: &Ports<'_>, machine: &Machine, drive: impl AsyncFnOnce(DuplexStream)) {
    let (device, hu) = tokio::io::duplex(65536);
    let (result, ()) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(session::run(device, machine, None, ports), drive(hu))
    })
    .await
    .expect("video replay timed out");
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn only_the_selected_queue_replaces_a_backlog_with_a_legal_idr() {
    let (tx, mut requests) = mpsc::unbounded_channel();
    let ports = ports(&Host, Arc::new(Presses(tx)));
    let sink = ports.outlet.sink();
    sink.stream(true);
    for channel in ["20772104", "20062100"] {
        replay(&ports, &Machine::default(), async |mut hu| {
            start(&mut hu, channel).await;
            requests.recv().await.unwrap();
            // P2L's connection screen and a phone IDR exceed 256 KiB by one byte.
            sink.video(picture(17_504, true), true);
            sink.video(picture(244_641, true), true);
            if channel != "20772104" {
                assert_eq!(expect(&mut hu, VIDEO_DATA).await.len(), 17_504);
            }
            assert_eq!(expect(&mut hu, VIDEO_DATA).await.len(), 244_641);
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn complete_access_units_obey_the_selected_limit_and_reconnect_starts_fresh() {
    let (tx, mut requests) = mpsc::unbounded_channel();
    let ports = ports(&Host, Arc::new(Presses(tx)));
    let machine = Machine::default();
    let sink = ports.outlet.sink();
    sink.stream(true);
    for channel in ["20772104", "20062100"] {
        replay(&ports, &machine, async |mut hu| {
            start(&mut hu, channel).await;
            let started = requests.recv().await.unwrap();
            if channel == "20772104" {
                for idr in [false, true] {
                    for over in [580_001, 600 * 1024 + 1] {
                        let prefix = picture(580_000, idr);
                        sink.video(prefix.clone(), idr);
                        sink.video(picture(over, idr), idr);
                        sink.video(vec![1], false);
                        sink.video(vec![], false);
                        sink.video(vec![2], false);
                        assert!(expect(&mut hu, VIDEO_DATA).await == prefix);
                        assert!(expect(&mut hu, VIDEO_DATA).await.is_empty());
                        // A legal large IDR can replace the entire unsent prefix.
                        sink.video(picture(580_000, true), true);
                        assert!(expect(&mut hu, VIDEO_DATA).await == picture(580_000, true));
                        sink.video(vec![3], false);
                        assert_eq!(expect(&mut hu, VIDEO_DATA).await, [3]);
                    }
                }
                // An ordinary refresh keeps delta frames flowing. A subsequent
                // oversize picture changes the same retry into required recovery.
                expect(&mut hu, VIDEO_HEARTBEAT).await;
                expect(&mut hu, VIDEO_HEARTBEAT).await;
                assert_eq!(
                    requests.recv().await.unwrap() - started,
                    Duration::from_secs(2)
                );
                sink.video(vec![4], false);
                assert_eq!(expect(&mut hu, VIDEO_DATA).await, [4]);
                sink.video(picture(580_001, false), false);
                sink.video(vec![5], false);
                expect(&mut hu, VIDEO_HEARTBEAT).await;
                assert_eq!(
                    requests.recv().await.unwrap() - started,
                    Duration::from_millis(3500)
                );
            } else {
                for idr in [false, true] {
                    let body = picture(580_001, idr);
                    sink.video(body.clone(), idr);
                    assert!(expect(&mut hu, VIDEO_DATA).await == body);
                }
                for _ in 0..3 {
                    expect(&mut hu, VIDEO_HEARTBEAT).await;
                }
                assert!(requests.is_empty());
            }
        })
        .await;
    }
}

struct Panel {
    preset: Option<Preset>,
    named: std::sync::Mutex<Vec<(u32, u32, u32)>>,
    touch: std::sync::Mutex<Option<(u16, u16)>>,
}

impl Delegate for Panel {
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        Host.behavior()
    }
    fn session(&self, _: bool) {}
    fn screen_named(&self, width: u32, height: u32, fps: u32) {
        self.named.lock().unwrap().push((width, height, fps));
    }
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> ScreenOverride {
        ScreenOverride::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        ChannelEntry {
            preset: self.preset,
        }
    }
}

impl Input for Panel {
    fn press(&self, command: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        let Command::Touch([primary, _]) = command else {
            panic!("unexpected {command:?}")
        };
        *self.touch.lock().unwrap() = Some((primary.x, primary.y));
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test(start_paused = true)]
async fn first_init_fixes_the_canvas_but_keeps_the_host_table_and_car_fps_rules() {
    let preset = Some(Preset {
        width: 1024,
        height: 600,
        fps: 50,
    });
    for (channel, fps, table, asked, rate, changed) in [
        ("20772104", Some(60), preset, 25, 60, 60),
        ("20772104", None, preset, 25, 50, 50),
        ("20772104", None, None, 25, 25, 48),
        ("20772104", None, None, 90, 30, 48),
        ("20772105", None, None, 25, 25, 48),
    ] {
        let panel = Arc::new(Panel {
            preset: table,
            named: Default::default(),
            touch: Default::default(),
        });
        let ports = ports(&*panel, panel.clone());
        let machine = Machine {
            screen: ScreenOverride {
                size: Some(Size {
                    width: 1920,
                    height: 1080,
                }),
                fps,
            },
            ..Default::default()
        };
        let (width, height) = if channel == "20772104" {
            (1280, 720)
        } else {
            (1920, 1080)
        };
        replay(&ports, &machine, async |mut hu| {
            introduce(&mut hu, 2, channel).await;
            let request = proto::video_encoder_info(VideoEncoderInfo {
                width: 800,
                height: 480,
                frame_rate: asked,
            });
            let agreed = proto::video_encoder_info(VideoEncoderInfo {
                width,
                height,
                frame_rate: rate,
            });
            send(&mut hu, HU_VIDEO_ENCODER_INIT, &request).await;
            assert_eq!(expect(&mut hu, VIDEO_ENCODER_INIT_DONE).await, agreed);
            expect(&mut hu, FOREGROUND).await;
            send(
                &mut hu,
                HU_VIDEO_ENCODER_FRAME_RATE_CHANGE,
                &proto::frame_rate(48),
            )
            .await;
            assert_eq!(
                expect(&mut hu, VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE).await,
                proto::frame_rate(changed)
            );
            if channel != "20772104" {
                identify(&mut hu, "20772104").await;
            }
            send(
                &mut hu,
                TOUCH_ACTION,
                &[8, 0, 16, 0xff, 0x1f, 24, 0xff, 0x1f],
            )
            .await;
            send(&mut hu, HU_VIDEO_ENCODER_INIT, &[]).await;
            assert_eq!(expect(&mut hu, VIDEO_ENCODER_INIT_DONE).await, agreed);
            assert_eq!(
                *panel.named.lock().unwrap(),
                [(width as u32, height as u32, rate as u32)]
            );
            assert_eq!(
                *panel.touch.lock().unwrap(),
                Some((width as u16 - 1, height as u16 - 1))
            );
        })
        .await;
    }
}

async fn foreground(hu: &mut DuplexStream, signal: u32) {
    send(hu, signal, &[]).await;
    if signal == HU_GO_TO_FOREGROUND {
        assert!(expect(hu, GO_TO_FOREGROUND_RESPONSE).await.is_empty());
    }
}

async fn video_data(hu: &mut DuplexStream, body: &[u8], ms: u32) {
    let chunk = frame::read_chunk(hu).await.unwrap().unwrap();
    assert_eq!(chunk.channel, frame::VIDEO);
    let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
    assert_eq!(msg.service_type, VIDEO_DATA);
    assert_eq!(msg.body, body);
    assert_eq!(msg.timestamp_ms, Some(ms));
}

#[tokio::test(start_paused = true)]
async fn pause_keepalives_stop_on_start_or_either_foreground_signal() {
    for signal in [
        HU_GO_TO_FOREGROUND,
        HU_VEHICLE_FOREGROUND,
        HU_VIDEO_ENCODER_START,
    ] {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let ports = ports(&Host, Arc::new(Presses(tx)));
        let sink = ports.outlet.sink();
        sink.stream(true);
        replay(&ports, &Machine::default(), async |mut hu| {
            let epoch = Instant::now();
            let late = signal == HU_VIDEO_ENCODER_START;
            start(&mut hu, if late { "20062100" } else { "20772104" }).await;
            requests.recv().await.unwrap();
            tokio::time::advance(Duration::from_millis(123)).await;
            send(&mut hu, HU_VIDEO_ENCODER_PAUSE, &[]).await;
            let paused = Instant::now();
            if late {
                identify(&mut hu, "20062100").await;
                tokio::time::advance(Duration::from_millis(750)).await;
                identify(&mut hu, "20772104").await;
            }
            for secs in [2, 4] {
                let due = paused + Duration::from_secs(secs);
                video_data(&mut hu, &[], (due - epoch).as_millis() as u32).await;
                assert_eq!(Instant::now(), due);
            }
            assert!(requests.is_empty());
            ports.report.with(|s| assert!(!s.carlife.encoding));
            let resumed = Instant::now();
            foreground(&mut hu, signal).await;
            assert_eq!(requests.recv().await.unwrap(), resumed);
            ports.report.with(|s| assert!(s.carlife.encoding));
            // P2L discards deltas referring to pictures lost during PAUSE.
            sink.video(vec![0], false);
            sink.video(vec![1], true);
            sink.video(vec![2], false);
            video_data(&mut hu, &[1], 0).await;
            video_data(&mut hu, &[2], 0).await;
            for _ in 0..3 {
                expect(&mut hu, VIDEO_HEARTBEAT).await;
            }
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn playing_foreground_shares_the_idr_budget_and_preserves_delta_frames_and_time() {
    for signal in [HU_GO_TO_FOREGROUND, HU_VEHICLE_FOREGROUND] {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let ports = ports(&Host, Arc::new(Presses(tx)));
        let sink = ports.outlet.sink();
        sink.stream(true);
        replay(&ports, &Machine::default(), async |mut hu| {
            start(&mut hu, "20772104").await;
            let started = requests.recv().await.unwrap();
            sink.video(vec![1], true);
            video_data(&mut hu, &[1], 0).await;
            tokio::time::advance(Duration::from_millis(750)).await;
            foreground(&mut hu, signal).await;
            foreground(&mut hu, signal).await;
            sink.video(vec![2], false);
            video_data(&mut hu, &[2], 750).await;
            assert_eq!(
                requests.recv().await.unwrap() - started,
                Duration::from_millis(1500)
            );
            assert!(requests.is_empty());
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn foreground_never_bypasses_initial_start_and_generic_or_v1_pause_stays_quiet() {
    for (channel, major, started) in [
        ("20772104", 2, false),
        ("20772105", 2, true),
        ("20772104", 1, true),
    ] {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let ports = ports(&Host, Arc::new(Presses(tx)));
        ports.outlet.sink().stream(true);
        replay(&ports, &Machine::default(), async |mut hu| {
            introduce(&mut hu, major, channel).await;
            for signal in [HU_VEHICLE_FOREGROUND, HU_GO_TO_FOREGROUND] {
                foreground(&mut hu, signal).await;
            }
            send(&mut hu, HU_VIDEO_ENCODER_INIT, &[]).await;
            expect(&mut hu, VIDEO_ENCODER_INIT_DONE).await;
            expect(&mut hu, FOREGROUND).await;
            assert!(requests.is_empty());
            if started {
                send(&mut hu, HU_VIDEO_ENCODER_START, &[]).await;
                requests.recv().await.unwrap();
            } else {
                foreground(&mut hu, HU_VEHICLE_FOREGROUND).await;
                foreground(&mut hu, HU_GO_TO_FOREGROUND).await;
                ports.report.with(|s| assert!(!s.carlife.encoding));
            }
            send(&mut hu, HU_VIDEO_ENCODER_PAUSE, &[]).await;
            if major == 2 {
                foreground(&mut hu, HU_VEHICLE_FOREGROUND).await;
                foreground(&mut hu, HU_GO_TO_FOREGROUND).await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(2100), frame::read_chunk(&mut hu))
                    .await
                    .is_err()
            );
            ports.report.with(|s| assert!(!s.carlife.encoding));
            assert!(requests.is_empty());
        })
        .await;
    }
}

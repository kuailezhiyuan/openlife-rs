use super::*;
use crate::machine::{ScreenOverride, Size};
use tokio::time::advance;

#[derive(Default)]
pub(super) struct Mobile {
    sessions: Mutex<Vec<bool>>,
}

impl Delegate for Mobile {
    fn mobile_identity(&self, _: &Machine) -> proto::MobileIdentity {
        proto::MobileIdentity {
            device: proto::DeviceInfo {
                os: "Android".into(),
                brand: "lycarplay".into(),
                model: "CatPlay P2L".into(),
                sdk_int: 29,
                ..Default::default()
            },
            manufacturer: "lycarplay".into(),
            sdk: "29".into(),
            carlife_version: "2.0".into(),
            carlife_type: 1,
        }
    }
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        Box::new(navigation::Subscribed::default())
    }
    fn session(&self, up: bool) {
        self.sessions.lock().unwrap().push(up);
    }
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> ScreenOverride {
        ScreenOverride::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        ChannelEntry::default()
    }
}

#[tokio::test(start_paused = true)]
async fn truncated_video_requests_never_receive_a_cached_or_default_reply() {
    let mobile = Mobile::default();
    let report = Arc::new(Report::new());
    let ports = ports(quiet(), &mobile, home(), report, no_location());
    let machine = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async {
        let mut car = Car { pipe };
        car.handshake(preset()).await;
        car.send(HU_VIDEO_ENCODER_INIT, &[8, 1, 128]).await;
        car.send(HU_VIDEO_ENCODER_FRAME_RATE_CHANGE, &[8, 24, 128])
            .await;
        car.send(HU_GO_TO_FOREGROUND, &[]).await;
        car.expect(GO_TO_FOREGROUND_RESPONSE).await;
        assert_eq!(car.change_rate(0).await, preset().frame_rate);
    };
    let (result, ()) = tokio::join!(run(device, &machine, None, &ports), peer);
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn opening_and_video_progress_before_the_module_deadline() {
    let mobile = Mobile::default();
    let report = Arc::new(Report::new());
    let ports = ports(quiet(), &mobile, home(), report.clone(), no_location());
    let machine = Machine {
        screen: ScreenOverride {
            size: Some(Size {
                width: 1280,
                height: 720,
            }),
            fps: Some(30),
        },
        ..Machine::default()
    };
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async {
        let mut car = Car { pipe };
        let start = Instant::now();
        // Honda frames 1–5. The HU waits for our complete greeting.
        let info = car.greet(2).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(info.body, b"\x0a\x07Android\x22\x09lycarplay\x6a\x09lycarplay\x72\x0bCatPlay P2L\xa2\x01\x0229\xa8\x01\x1d\xc2\x01\x032.0\xc8\x01\x01");
        assert!(report.session_up());
        assert_eq!(*mobile.sessions.lock().unwrap(), [true]);

        // Frames 6–12, omitting vehicle identifiers. Use HeadSwap's empty
        // feature request even though the captured box advertised multi-touch.
        advance(Duration::from_millis(239)).await;
        car.send(HU_DATA_SUBSCRIBE, &[8, 1, 18, 2, 8, 0]).await;
        car.send(HU_INFO, &[]).await;
        car.send(HU_STATISTIC_INFO, &statistics("20772104")).await;
        assert_eq!(
            car.expect(DATA_SUBSCRIBE_DONE).await.body,
            [8, 1, 18, 4, 8, 0, 16, 1]
        );
        assert_eq!(car.expect_statistics_reply().await.body, [8, 1]);
        assert!(report.json(serde_json::Value::Null)["accepted"].is_null());

        advance(Duration::from_millis(172)).await;
        car.send(HU_VIDEO_ENCODER_INIT, &[8, 128, 8, 16, 128, 6, 24, 30])
            .await;
        assert_eq!(
            car.expect(VIDEO_ENCODER_INIT_DONE).await.body,
            [8, 128, 10, 16, 208, 5, 24, 30]
        );
        car.expect(FOREGROUND).await;
        advance(Duration::from_millis(88)).await;
        car.send(HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        car.send(HU_PROTOCOL_VERSION, &[8, 3, 16, 0]).await;
        car.send(HU_INFO, &[]).await;
        car.ask(&[0]).await;
        assert_eq!(start.elapsed(), Duration::from_millis(499));
        let modules = car.expect(MODULE_STATUS).await;
        assert_eq!(start.elapsed(), Duration::from_millis(500));
        assert_eq!(
            modules.body,
            proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 0), (6, 0), (8, 0), (9, 0)])
        );
        assert_eq!(report.json(serde_json::Value::Null)["protocol"]["major"], 2);
        car.send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[0])).await;
        advance(Duration::from_millis(108)).await;
        car.start_the_encoder().await;
        assert_eq!(report.json(serde_json::Value::Null)["encoding"], true);
        car.expect_silence(Duration::from_millis(501)).await;
    };
    let (result, ()) = tokio::join!(run(device, &machine, None, &ports), peer);
    result.unwrap();
    assert_eq!(*mobile.sessions.lock().unwrap(), [true, false]);
}

#[tokio::test(start_paused = true)]
async fn authentication_uses_the_announced_identity_without_blocking_init_or_start() {
    let mobile = Mobile::default();
    let report = Arc::new(Report::new());
    let ports = ports(quiet(), &mobile, home(), report.clone(), no_location());
    let machine = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async {
        let mut car = Car { pipe };
        car.send(HU_PROTOCOL_VERSION, &[8, 2]).await;
        car.greet(2).await;
        // Synthetic challenge using the P2L identity. Honda sent no challenge.
        car.send(HU_AUTHEN_REQUEST, &challenge("2.0;abc;ignored"))
            .await;
        let format = proto::video_encoder_info(asked());
        car.send(HU_VIDEO_ENCODER_INIT, &format).await;
        car.send(HU_VIDEO_ENCODER_START, &[]).await;
        assert_eq!(
            car.expect(MD_AUTHEN_RESPONSE).await.body,
            b"\x0a\x2007adf2f6da3a11ad800d0674152b958e"
        );
        assert_eq!(car.expect(VIDEO_ENCODER_INIT_DONE).await.body, format);
        car.expect(FOREGROUND).await;
        car.send(HU_AUTHEN_RESULT, &[8, 1, 16, 128]).await;
        assert_eq!(car.change_rate(20).await, 20);
        assert!(report.json(serde_json::Value::Null)["accepted"].is_null());
        car.send(HU_AUTHEN_RESULT, &[8, 0]).await;
        car.send(HU_VIDEO_ENCODER_INIT, &proto::video_encoder_info(preset()))
            .await;
        assert_eq!(car.expect(VIDEO_ENCODER_INIT_DONE).await.body, format);
        car.ask(&[0]).await;
        let state = report.json(serde_json::Value::Null);
        assert_eq!(state["challenge_answered"], true);
        assert_eq!(state["accepted"], false);
        assert_eq!(state["encoding"], true);
        assert_eq!(state["frame_rate"], 20);
        assert_eq!(car.change_rate(0).await, 20);
        car.send(HU_AUTHEN_REQUEST, &challenge("A_4.6.0")).await;
        car.ask(&[0]).await;
        let state = report.json(serde_json::Value::Null);
        assert_eq!(state["challenge_answered"], false);
        assert!(state["accepted"].is_null());
    };
    let (result, ()) = tokio::join!(run(device, &machine, None, &ports), peer);
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn only_v2_with_a_nonce_uses_md5_when_a_signer_is_installed() {
    let (pem, _) = a_key_of_its_own();
    let signer = auth::Signer::from_pem(&pem).unwrap();
    let signer_for_peer = signer.clone();
    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let machine = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async move {
        let mut car = Car { pipe };
        car.greet(3).await;
        car.send(HU_AUTHEN_REQUEST, &[10, 1, 255]).await;
        car.send(HU_AUTHEN_REQUEST, &challenge("2.0;日期\0😀"))
            .await;
        assert_eq!(
            car.expect(MD_AUTHEN_RESPONSE).await.body,
            b"\x0a\x20b631ca75e3232e7e57e73acfeee7a973"
        );
        for text in ["2.0;", "2.0;;extra", "hello_4.6.0"] {
            car.send(HU_AUTHEN_REQUEST, &challenge(text)).await;
            let expected = signer_for_peer.answer(text).unwrap();
            assert_eq!(
                car.expect(MD_AUTHEN_RESPONSE).await.body,
                proto::authen_response(&expected)
            );
        }
    };
    let (result, ()) = tokio::join!(run(device, &machine, Some(signer), &ports), peer);
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_initial_snapshot_preserves_early_music_activity() {
    let watched = Watched::default();
    let ports = ports(
        Arc::new(Outlet::new()),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let machine = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async move {
        let mut car = Car { pipe };
        car.greet(1).await;
        sink.media(Media::Format {
            rate: 44100,
            channels: 2,
        });
        for id in [
            MEDIA_INIT,
            MEDIA_STOP,
            MEDIA_INIT,
            MODULE_STATUS,
            MODULE_STATUS,
        ] {
            car.expect(id).await;
        }
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_statuses(&[(1, 0), (2, 0), (3, 1), (4, 0), (6, 0)])
        );
    };
    let (result, ()) = tokio::join!(run(device, &machine, None, &ports), peer);
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn partial_writes_do_not_commit_session_up_or_challenge_answered() {
    let watched = Watched::default();
    let report = Arc::new(Report::new());
    let ports = ports(quiet(), &watched, home(), report.clone(), no_location());
    let machine = Machine::default();
    for fail_auth in [false, true] {
        let (device, pipe) = tokio::io::duplex(frame::OUTER_HEAD);
        let peer = async move {
            let mut car = Car { pipe };
            if fail_auth {
                car.greet(2).await;
                car.send(HU_AUTHEN_REQUEST, &challenge("2.0;abc")).await;
            } else {
                car.send(HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
                for id in [MATCH_STATUS, FOREGROUND, SCREEN_ON] {
                    car.expect(id).await;
                }
            }
            use tokio::io::AsyncReadExt;
            car.pipe
                .read_exact(&mut [0; frame::OUTER_HEAD])
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(run(device, &machine, None, &ports), peer);
        assert_eq!(
            result
                .unwrap_err()
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .kind(),
            std::io::ErrorKind::BrokenPipe
        );
        if fail_auth {
            assert_eq!(
                report.json(serde_json::Value::Null)["challenge_answered"],
                false
            );
        } else {
            assert!(watched.sessions.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn statistics_are_answered_even_before_version_and_do_not_open_a_session() {
    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let settings = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async {
        let mut car = Car { pipe };
        car.send(HU_STATISTIC_INFO, &statistics("20062100")).await;
        assert_eq!(car.expect_statistics_reply().await.body, [8, 1]);
        car.send(HU_INFO, &[]).await;
        car.send(HU_PROTOCOL_VERSION, &[8, 2]).await;
        car.expect_silence(Duration::from_millis(501)).await;
        assert!(!ports.report.session_up());
        assert!(watched.sessions.lock().unwrap().is_empty());
        assert_eq!(
            car.greet(2).await.body,
            watched.mobile_identity(&settings).encode()
        );
        car.expect(MODULE_STATUS).await;
        assert_eq!(*watched.sessions.lock().unwrap(), [true]);
    };
    let (result, ()) = tokio::join!(run(device, &settings, None, &ports), peer);
    result.unwrap();
    assert_eq!(*watched.sessions.lock().unwrap(), [true, false]);
}

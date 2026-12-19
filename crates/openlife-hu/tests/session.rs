use openlife_hu::{run, BtFeatureConfig, Command, Config, Event};
use openlife_proto::{
    auth, frame, proto,
    service::*,
    transport::{Multiplexed, Sender, Transport},
    vehicle::{Speed, VehicleData},
    Chunk, DeviceInfo, InputEvent, VideoEncoderInfo,
};
use tokio::{
    io::{duplex, AsyncWriteExt, DuplexStream},
    sync::mpsc,
    task::JoinHandle,
};

// Queue admission alone leaves the last frame unwritten on shutdown.
struct Queued(DuplexStream, Option<u32>);
struct Confirmed(Multiplexed<tokio::io::WriteHalf<DuplexStream>>, Option<u32>);

impl Transport for Queued {
    type Rx = <Multiplexed<DuplexStream> as Transport>::Rx;
    type Tx = Confirmed;
    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = Multiplexed(self.0).split();
        (rx, Confirmed(tx, self.1))
    }
}
impl Sender for Confirmed {
    async fn send(&mut self, chunk: Chunk) -> std::io::Result<()> {
        let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
        assert!(
            !matches!(msg.service_type, TOUCH_HARD_KEY | HU_AUTHEN_RESULT),
            "unconfirmed terminal write"
        );
        self.0.send(chunk).await
    }
    async fn send_confirmed(&mut self, chunk: Chunk) -> std::io::Result<()> {
        if self.1
            == Some(
                frame::decode(chunk.channel, &chunk.body)
                    .unwrap()
                    .service_type,
            )
        {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        self.0.send_confirmed(chunk).await
    }
}

const STREAM_CAPACITY: usize = 4096;

struct Peer {
    io: DuplexStream,
    commands: mpsc::Sender<Command>,
    events: mpsc::UnboundedReceiver<Event>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Peer {
    async fn start() -> Self {
        Self::with_usb_retry(false).await
    }

    async fn with_usb_retry(resume_usb: bool) -> Self {
        Self::configured(resume_usb, STREAM_CAPACITY, None).await
    }

    async fn configured(resume_usb: bool, capacity: usize, delay: Option<u32>) -> Self {
        let (io, hu) = duplex(capacity);
        let (commands, rx) = mpsc::channel(4);
        let (tx, events) = mpsc::unbounded_channel();
        let config = Config {
            resume_usb,
            features: vec![("test".into(), 1)],
            ..Default::default()
        };
        let task = tokio::spawn(run(Queued(hu, delay), config, rx, move |event| {
            tx.send(event).unwrap()
        }));
        let mut peer = Self {
            io,
            commands,
            events,
            task,
        };
        assert_eq!(
            proto::decode_protocol_version(&peer.expect(HU_PROTOCOL_VERSION).await),
            (4, 2)
        );
        peer
    }

    async fn expect(&mut self, service: u32) -> Vec<u8> {
        let chunk = frame::read_chunk(&mut self.io).await.unwrap().unwrap();
        assert_eq!(chunk.channel, service >> 16);
        let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
        assert_eq!(msg.service_type, service);
        msg.body
    }

    async fn send(&mut self, service: u32, body: &[u8]) {
        let channel = service >> 16;
        frame::write_chunk(
            &mut self.io,
            channel,
            &frame::encode(channel, service, 42, body),
        )
        .await
        .unwrap();
    }

    async fn challenge(&mut self) -> String {
        let mobile = proto::MobileIdentity {
            device: DeviceInfo {
                brand: "Example".into(),
                model: "Phone".into(),
                ..Default::default()
            },
            sdk: "31".into(),
            ..Default::default()
        };
        self.send(
            MATCH_STATUS,
            &proto::protocol_version_match_status(proto::MATCH),
        )
        .await;
        self.send(FOREGROUND, &[]).await;
        self.send(MD_INFO, &mobile.encode()).await;
        assert_eq!(
            proto::decode_statistic_info(&self.expect(HU_STATISTIC_INFO).await).channel,
            Config::default().statistics.channel
        );
        assert_eq!(
            self.expect(HU_INFO).await,
            proto::device_info(&Config::default().device)
        );
        let request = self.expect(HU_AUTHEN_REQUEST).await;
        let nonce = proto::decode_authen_request(&request)
            .unwrap()
            .strip_prefix("2.0;")
            .unwrap();
        assert!(!nonce.is_empty());
        auth::answer_md5_v2(&mobile, nonce)
    }

    async fn init(&mut self) {
        let answer = self.challenge().await;
        self.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
            .await;
        self.send(FEATURE_CONFIG_REQUEST, &[]).await;
        assert_eq!(
            proto::decode_feature_configs(&self.expect(HU_FEATURE_CONFIG_RESPONSE).await),
            [("test".to_owned(), 1)]
        );
        self.send(MD_AUTHEN_RESPONSE, &proto::authen_response(&answer))
            .await;
        assert_eq!(
            proto::decode_authen_result(&self.expect(HU_AUTHEN_RESULT).await),
            Some(true)
        );
        assert_eq!(
            proto::decode_video_encoder_info(&self.expect(HU_VIDEO_ENCODER_INIT).await),
            Config::default().video
        );
    }

    async fn play(&mut self) {
        self.init().await;
        let negotiated = VideoEncoderInfo {
            width: 800,
            height: 480,
            frame_rate: 24,
        };
        self.send(
            VIDEO_ENCODER_INIT_DONE,
            &proto::video_encoder_info(negotiated),
        )
        .await;
        self.expect(HU_VIDEO_ENCODER_START).await;
        assert!(
            matches!(self.events.recv().await, Some(Event::Ready { mobile, video }) if mobile.sdk == "31" && video == negotiated)
        );
    }

    async fn fails(self, reason: &str) {
        let error = self.task.await.unwrap().unwrap_err();
        assert!(error.to_string().contains(reason), "{error:#}");
    }
}

#[tokio::test(start_paused = true)]
async fn heartbeat_and_controls_preserve_partial_frame() {
    let mut peer = Peer::start().await;
    peer.play().await;
    let data = [0, 0, 0, 1, 0x65];
    let video = frame::encode(frame::VIDEO, VIDEO_DATA, 123, &data);
    let head = frame::outer_head(frame::VIDEO, video.len());
    peer.io.write_all(&head[..3]).await.unwrap();
    peer.expect(VIDEO_HEARTBEAT).await;
    peer.commands
        .send(Command::Input(InputEvent::Key(14)))
        .await
        .unwrap();
    assert_eq!(
        InputEvent::decode(TOUCH_HARD_KEY, &peer.expect(TOUCH_HARD_KEY).await),
        Some(InputEvent::Key(14))
    );
    peer.io.write_all(&head[3..]).await.unwrap();
    peer.io.write_all(&video).await.unwrap();
    assert!(
        matches!(peer.events.recv().await, Some(Event::Video { timestamp_ms: 123, data: bytes }) if bytes == data)
    );
    for service in [MEDIA_DATA, NAVI_TTS_DATA, VR_DATA] {
        peer.send(service, &[1, 2]).await;
        assert!(
            matches!(peer.events.recv().await, Some(Event::Audio(msg)) if msg.service_type == service && msg.timestamp_ms == Some(42) && msg.body == [1,2])
        );
    }
    peer.commands.send(Command::Pause).await.unwrap();
    peer.expect(HU_VIDEO_ENCODER_PAUSE).await;
    for _ in 0..12 {
        peer.expect(VIDEO_HEARTBEAT).await;
    }
    peer.commands.send(Command::Resume).await.unwrap();
    peer.expect(HU_VIDEO_ENCODER_START).await;
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn rejects_bad_challenge_before_video_init() {
    let mut peer = Peer::start().await;
    peer.challenge().await;
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.send(MD_AUTHEN_RESPONSE, &proto::authen_response("wrong"))
        .await;
    assert_eq!(
        proto::decode_authen_result(&peer.expect(HU_AUTHEN_RESULT).await),
        Some(false)
    );
    assert!(frame::read_chunk(&mut peer.io).await.unwrap().is_none());
    peer.fails("challenge").await;
}

#[tokio::test(start_paused = true)]
async fn rejects_mismatch_and_early_or_invalid_init() {
    let mut peer = Peer::start().await;
    peer.send(MATCH_STATUS, &proto::protocol_version_match_status(0))
        .await;
    peer.fails("version mismatch").await;
    let mut peer = Peer::start().await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    peer.fails("unexpected VIDEO_ENCODER_INIT_DONE").await;
    let mut peer = Peer::start().await;
    peer.init().await;
    peer.send(VIDEO_ENCODER_INIT_DONE, &[]).await;
    peer.fails("invalid video format").await;
    let mut peer = Peer::start().await;
    peer.init().await;
    let mut truncated = proto::video_encoder_info(Config::default().video);
    truncated.push(0x80);
    peer.send(VIDEO_ENCODER_INIT_DONE, &truncated).await;
    peer.fails("invalid video format").await;
}

#[tokio::test(start_paused = true)]
async fn timeout_waiting_for_handshake_or_video() {
    let mut peer = Peer::start().await;
    peer.send(VIDEO_HEARTBEAT, &[]).await;
    peer.fails("timed out during version").await;
    let mut peer = Peer::start().await;
    peer.play().await;
    for _ in 0..6 {
        peer.expect(VIDEO_HEARTBEAT).await;
    }
    peer.send(VIDEO_HEARTBEAT, &[]).await;
    for _ in 0..6 {
        peer.expect(VIDEO_HEARTBEAT).await;
    }
    peer.fails("timed out during video playback").await;
}

#[tokio::test(start_paused = true)]
async fn preserves_audio_before_ready() {
    let mut peer = Peer::start().await;
    // Independent TCP audio can overtake even MATCH_STATUS.
    for (service, body) in [
        (MEDIA_INIT, proto::media_init(44100, 2)),
        (MEDIA_DATA, vec![1, 2, 3, 4]),
    ] {
        peer.send(service, &body).await;
        assert!(
            matches!(peer.events.recv().await, Some(Event::Audio(msg)) if msg.service_type == service && msg.body == body)
        );
    }
    peer.io.shutdown().await.unwrap();
    peer.fails("disconnected during handshake").await;
}

#[tokio::test(start_paused = true)]
async fn audio_and_controls_keep_receive_order_and_event_kind_across_ready() {
    let mut peer = Peer::start().await;
    let sequence = [
        (MODULE_STATUS, false),
        (MEDIA_INIT, true),
        (MEDIA_SEEK_TO, false),
        (MEDIA_DATA_ENCODE, false),
        (MEDIA_INFO, false),
        (MEDIA_PROGRESS_BAR, false),
        (NAVI_TTS_DATA, true),
        (NAVI_TTS_INTERRUPT, false),
        (NAVI_TTS_FEED_END, false),
        (MIC_RECORD_PREPARE_START, false),
        (MIC_SOUND_EFFECT_START, false),
        (MIC_RECORD_WAKEUP_START, false),
        (MIC_RECOG_START, false),
        (VR_MODULE_STATUS, false),
        (VR_DATA, true),
        (VR_AUDIO_INTERRUPT, false),
        (VR_AUDIO_FEED_END, false),
        (MIC_RECORD_END, false),
    ];
    for ready in [false, true] {
        if ready {
            peer.play().await;
        }
        for (service, _) in sequence {
            peer.send(service, &service.to_be_bytes()).await;
        }
        for (service, audio) in sequence {
            let msg = match peer.events.recv().await.unwrap() {
                Event::Audio(msg) if audio => msg,
                Event::Control(msg) if !audio => msg,
                event => panic!("expected {service:#x}, got {event:?}"),
            };
            assert_eq!(msg.service_type, service);
            assert_eq!(
                msg.timestamp_ms,
                (service >> 16 != frame::CMD).then_some(42)
            );
            assert_eq!(msg.body, service.to_be_bytes());
        }
    }
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn raw_frames_use_actual_channel_and_preserve_timestamps() {
    let mut peer = Peer::start().await;
    peer.play().await;
    for (channel, service, body) in [
        (frame::VR, VR_MIC_DATA, &[1, 2, 3, 4][..]),
        (frame::TTS, NAVI_TTS_DONE, &[]),
        (frame::VR, VR_AUDIO_DONE, &[]),
        (frame::CMD, HU_MODULE_CONTROL, &[8, 1]),
        // A command service number on the dedicated vehicle lane.
        (frame::VEHICLE, HU_CAR_DATA_GEAR, &[8, 4]),
    ] {
        let body = frame::encode(channel, service, 0xfedc_ba98, body);
        peer.commands
            .send(Command::RawFrame(Chunk {
                channel,
                body: body.clone(),
            }))
            .await
            .unwrap();
        let chunk = frame::read_chunk(&mut peer.io).await.unwrap().unwrap();
        assert_eq!(chunk.channel, channel);
        assert_eq!(chunk.body, body);
    }
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn rejects_raw_frame_with_trailing_bytes() {
    let mut peer = Peer::start().await;
    peer.play().await;
    let mut body = frame::encode(frame::VR, VR_MIC_DATA, 42, &[1, 2]);
    body.push(3);
    peer.commands
        .send(Command::RawFrame(Chunk {
            channel: frame::VR,
            body,
        }))
        .await
        .unwrap();
    peer.fails("invalid HU raw frame").await;
}

#[tokio::test(start_paused = true)]
async fn requires_mobile_authentication_result() {
    let mut peer = Peer::start().await;
    let answer = peer.challenge().await;
    peer.send(MD_AUTHEN_RESPONSE, &proto::authen_response(&answer))
        .await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    assert!(peer.events.recv().await.is_none());
    peer.fails("MD_AUTHEN_RESULT").await;
}

#[tokio::test(start_paused = true)]
async fn blocked_input_keeps_video_flowing_and_finishes_on_shutdown() {
    let mut peer = Peer::start().await;
    peer.play().await;
    // Fill the outgoing stream so the final key cannot finish until the peer reads.
    let key_len =
        frame::OUTER_HEAD + frame::head_len(frame::TOUCH) + InputEvent::Key(14).encode().len();
    let keys = std::iter::repeat_n(14, STREAM_CAPACITY / key_len).chain([15]);
    for key in keys.clone() {
        peer.commands
            .send(Command::Input(InputEvent::Key(key)))
            .await
            .unwrap();
    }
    // Wait until the session has taken the last command before sending video.
    drop(
        peer.commands
            .reserve_many(peer.commands.max_capacity())
            .await
            .unwrap(),
    );
    for index in 0..12 {
        peer.send(VIDEO_DATA, &[index]).await;
    }
    for index in 0..12 {
        let event = tokio::time::timeout(std::time::Duration::from_millis(500), peer.events.recv())
            .await
            .expect("video stalled behind input");
        assert!(matches!(event, Some(Event::Video { data, .. }) if data == [index]));
    }
    drop(peer.commands);
    for key in keys {
        let chunk = frame::read_chunk(&mut peer.io).await.unwrap().unwrap();
        let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
        assert_eq!(
            InputEvent::decode(msg.service_type, &msg.body),
            Some(InputEvent::Key(key))
        );
    }
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn writes_last_input_before_shutdown() {
    let mut peer = Peer::start().await;
    peer.play().await;
    peer.commands
        .send(Command::Input(InputEvent::Key(14)))
        .await
        .unwrap();
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
    let chunk = frame::read_chunk(&mut peer.io).await.unwrap().unwrap();
    let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
    assert_eq!(
        InputEvent::decode(msg.service_type, &msg.body),
        Some(InputEvent::Key(14))
    );
}

#[tokio::test(start_paused = true)]
async fn reports_partial_frame_after_queued_audio() {
    let mut peer = Peer::start().await;
    peer.play().await;
    peer.send(MEDIA_DATA, &[1, 2]).await;
    peer.io.write_all(&[0, 0, 0]).await.unwrap();
    peer.io.shutdown().await.unwrap();
    assert!(matches!(peer.events.recv().await, Some(Event::Audio(msg)) if msg.body == [1, 2]));
    peer.fails("receive MD frame").await;
}

#[tokio::test(start_paused = true)]
async fn usb_restarts_a_persistent_session_once() {
    let mut peer = Peer::with_usb_retry(true).await;
    assert!(peer.expect(HU_VIDEO_ENCODER_PAUSE).await.is_empty());
    assert_eq!(
        peer.expect(HU_PROTOCOL_VERSION).await,
        proto::protocol_version(4, 2)
    );
    peer.play().await;
    peer.expect(VIDEO_HEARTBEAT).await;
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn usb_retries_version_periodically_until_matched() {
    let mut peer = Peer::with_usb_retry(true).await;
    assert!(peer.expect(HU_VIDEO_ENCODER_PAUSE).await.is_empty());
    assert_eq!(
        peer.expect(HU_PROTOCOL_VERSION).await,
        proto::protocol_version(4, 2)
    );
    assert_eq!(
        peer.expect(HU_PROTOCOL_VERSION).await,
        proto::protocol_version(4, 2)
    );
    peer.play().await;
    peer.expect(VIDEO_HEARTBEAT).await;
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn queued_input_waits_for_start_and_duplicate_controls_are_idempotent() {
    let mut peer = Peer::start().await;
    peer.commands
        .send(Command::Input(InputEvent::Key(14)))
        .await
        .unwrap();
    peer.play().await;
    assert_eq!(
        InputEvent::decode(TOUCH_HARD_KEY, &peer.expect(TOUCH_HARD_KEY).await),
        Some(InputEvent::Key(14))
    );
    for command in [
        Command::Pause,
        Command::Pause,
        Command::Resume,
        Command::Resume,
    ] {
        peer.commands.send(command).await.unwrap();
    }
    peer.expect(HU_VIDEO_ENCODER_PAUSE).await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    peer.expect(VIDEO_HEARTBEAT).await;
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn rejection_drains_a_busy_duplex_stream() {
    let mut peer = Peer::configured(false, 8, None).await;
    peer.challenge().await;
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.send(MD_AUTHEN_RESPONSE, &proto::authen_response("wrong"))
        .await;
    peer.send(MEDIA_DATA, &[0; 64]).await;
    assert_eq!(
        proto::decode_authen_result(&peer.expect(HU_AUTHEN_RESULT).await),
        Some(false)
    );
    peer.fails("invalid MD challenge").await;
}

#[tokio::test(start_paused = true)]
async fn playback_deadline_does_not_interrupt_pause() {
    let mut peer = Peer::configured(false, STREAM_CAPACITY, Some(HU_VIDEO_ENCODER_PAUSE)).await;
    peer.play().await;
    for _ in 0..9 {
        peer.expect(VIDEO_HEARTBEAT).await;
    }
    tokio::time::advance(std::time::Duration::from_millis(900)).await;
    peer.commands.send(Command::Pause).await.unwrap();
    peer.expect(HU_VIDEO_ENCODER_PAUSE).await;
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn video_burst_waits_for_ready() {
    let mut peer = Peer::configured(false, STREAM_CAPACITY, Some(HU_VIDEO_ENCODER_START)).await;
    peer.init().await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    for index in 0..12 {
        peer.send(VIDEO_DATA, &[index]).await;
    }
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));
    for index in 4..12 {
        assert!(
            matches!(peer.events.recv().await, Some(Event::Video { data, .. }) if data == [index])
        );
    }
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn early_md_info_and_system_plain_30_complete_without_challenge() {
    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let config = Config {
        version: (3, 0),
        dialect: openlife_hu::HandshakeDialect::SystemPlain30,
        ..Config::default()
    };
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    peer.expect(HU_PROTOCOL_VERSION).await;
    // Partial MD_INFO (empty brand/model/sdk) arriving before MATCH_STATUS.
    let partial = proto::MobileIdentity {
        device: DeviceInfo {
            os: "Android".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    peer.send(MD_INFO, &partial.encode()).await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    peer.expect(HU_VIDEO_ENCODER_INIT).await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn system_plain_32_acknowledges_admission_and_starts_video() {
    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let config = Config {
        version: (3, 2),
        dialect: openlife_hu::HandshakeDialect::SystemPlain32,
        ..Config::default()
    };
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    peer.expect(HU_PROTOCOL_VERSION).await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    peer.send(MD_INFO, &proto::MobileIdentity::default().encode())
        .await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.expect(HU_MD_AUTH_RESULT_ACK).await;
    peer.expect(HU_VIDEO_ENCODER_INIT).await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn carwith_41_encrypted_handshake_and_video() {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use openlife_proto::ContentCipher;
    use rsa::{pkcs8::DecodePublicKey, Pkcs1v15Encrypt, RsaPublicKey};

    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let config = Config {
        version: (4, 1),
        dialect: openlife_hu::HandshakeDialect::CarWithEncrypted41,
        ..Config::default()
    };
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    peer.expect(HU_PROTOCOL_VERSION).await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    let mobile = proto::MobileIdentity {
        device: DeviceInfo {
            brand: "Xiaomi".into(),
            model: "22081212C".into(),
            ..Default::default()
        },
        sdk: "33".into(),
        ..Default::default()
    };
    peer.send(MD_INFO, &mobile.encode()).await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    let challenge = proto::decode_authen_request(&peer.expect(HU_AUTHEN_REQUEST).await)
        .unwrap()
        .to_owned();
    let auth::Challenge::Md5V2 { nonce } = auth::parse_challenge(&challenge).unwrap() else {
        panic!("expected v2 challenge");
    };
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.expect(HU_MD_AUTH_RESULT_ACK).await;
    peer.send(
        MD_AUTHEN_RESPONSE,
        &proto::authen_response(&auth::answer_md5_v2(&mobile, nonce)),
    )
    .await;
    assert_eq!(
        proto::decode_authen_result(&peer.expect(HU_AUTHEN_RESULT).await),
        Some(true)
    );

    peer.send(MD_RSA_KEY_REQUEST, &[]).await;
    let pub_body = peer.expect(HU_RSA_PUBLIC_KEY).await;
    let pub_b64 = proto::decode_crypto_payload(&pub_body).unwrap();
    let pub_key = RsaPublicKey::from_public_key_der(&BASE64.decode(pub_b64).unwrap()).unwrap();
    let seed = [0x42u8; 16];
    let encrypted_seed = pub_key
        .encrypt(&mut rand::thread_rng(), Pkcs1v15Encrypt, &seed)
        .unwrap();
    peer.send(
        MD_AES_SEED,
        &proto::crypto_payload(&BASE64.encode(encrypted_seed)),
    )
    .await;
    peer.expect(HU_AES_ACK).await;
    peer.send(MD_ENCRYPT_READY, &[]).await;

    let cipher = ContentCipher::new(seed.to_vec()).unwrap();
    let enc_init = peer.expect(HU_VIDEO_ENCODER_INIT).await;
    let plain_init = cipher.decrypt(&enc_init).unwrap();
    assert_eq!(
        proto::checked_video_encoder_info(&plain_init),
        Some(Config::default().video)
    );

    let enc_done = cipher.encrypt(&proto::video_encoder_info(Config::default().video));
    peer.send(VIDEO_ENCODER_INIT_DONE, &enc_done).await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));

    let frame_plain = b"\x00\x00\x00\x01\x65encrypted-idr";
    peer.send(VIDEO_DATA, &cipher.encrypt(frame_plain)).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Video { data, .. }) if data == frame_plain
    ));

    // MEDIA_INIT is AES-encrypted while MEDIA_DATA remains raw PCM.
    let media_fmt = proto::media_init(44100, 2);
    peer.send(MEDIA_INIT, &cipher.encrypt(&media_fmt)).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Audio(msg)) if msg.service_type == MEDIA_INIT && msg.body == media_fmt
    ));
    let raw_pcm = vec![1, 2, 3, 4, 5]; // unaligned length proves no AES decrypt was attempted
    peer.send(MEDIA_DATA, &raw_pcm).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Audio(msg)) if msg.service_type == MEDIA_DATA && msg.body == raw_pcm
    ));

    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn system_plain_32_accepts_early_admission_before_md_info() {
    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let config = Config {
        version: (3, 2),
        dialect: openlife_hu::HandshakeDialect::SystemPlain32,
        ..Config::default()
    };
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    peer.expect(HU_PROTOCOL_VERSION).await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    // Admission arrives before MD_INFO.
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.send(MD_INFO, &proto::MobileIdentity::default().encode())
        .await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    peer.expect(HU_MD_AUTH_RESULT_ACK).await;
    peer.expect(HU_VIDEO_ENCODER_INIT).await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn carwith_41_accepts_md_authen_result_after_challenge_response() {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use openlife_proto::ContentCipher;
    use rsa::{pkcs8::DecodePublicKey, Pkcs1v15Encrypt, RsaPublicKey};

    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let config = Config {
        version: (4, 1),
        dialect: openlife_hu::HandshakeDialect::CarWithEncrypted41,
        ..Config::default()
    };
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    peer.expect(HU_PROTOCOL_VERSION).await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    let mobile = proto::MobileIdentity {
        device: DeviceInfo {
            brand: "Redmi".into(),
            model: "diting".into(),
            ..Default::default()
        },
        sdk: "35".into(),
        ..Default::default()
    };
    peer.send(MD_INFO, &mobile.encode()).await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    let challenge = proto::decode_authen_request(&peer.expect(HU_AUTHEN_REQUEST).await)
        .unwrap()
        .to_owned();
    let auth::Challenge::Md5V2 { nonce } = auth::parse_challenge(&challenge).unwrap() else {
        panic!("expected v2 challenge");
    };
    // Real Xiaomi CarLife sends MD_AUTHEN_RESPONSE before MD_AUTHEN_RESULT.
    peer.send(
        MD_AUTHEN_RESPONSE,
        &proto::authen_response(&auth::answer_md5_v2(&mobile, nonce)),
    )
    .await;
    assert_eq!(
        proto::decode_authen_result(&peer.expect(HU_AUTHEN_RESULT).await),
        Some(true)
    );
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.expect(HU_MD_AUTH_RESULT_ACK).await;

    peer.send(MD_RSA_KEY_REQUEST, &[]).await;
    let pub_body = peer.expect(HU_RSA_PUBLIC_KEY).await;
    let pub_b64 = proto::decode_crypto_payload(&pub_body).unwrap();
    let pub_key = RsaPublicKey::from_public_key_der(&BASE64.decode(pub_b64).unwrap()).unwrap();
    let seed = [0x11u8; 16];
    let encrypted_seed = pub_key
        .encrypt(&mut rand::thread_rng(), Pkcs1v15Encrypt, &seed)
        .unwrap();
    peer.send(
        MD_AES_SEED,
        &proto::crypto_payload(&BASE64.encode(encrypted_seed)),
    )
    .await;
    peer.expect(HU_AES_ACK).await;
    peer.send(MD_ENCRYPT_READY, &[]).await;

    let cipher = ContentCipher::new(seed.to_vec()).unwrap();
    let enc_init = peer.expect(HU_VIDEO_ENCODER_INIT).await;
    assert_eq!(
        proto::checked_video_encoder_info(&cipher.decrypt(&enc_init).unwrap()),
        Some(Config::default().video)
    );
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &cipher.encrypt(&proto::video_encoder_info(Config::default().video)),
    )
    .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn standard_accepts_early_md_authen_result_before_md_info() {
    let mut peer = Peer::start().await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    let mobile = proto::MobileIdentity {
        device: DeviceInfo {
            brand: "Test".into(),
            model: "Standard".into(),
            ..Default::default()
        },
        sdk: "34".into(),
        ..Default::default()
    };
    peer.send(MD_INFO, &mobile.encode()).await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    let challenge = proto::decode_authen_request(&peer.expect(HU_AUTHEN_REQUEST).await)
        .unwrap()
        .to_owned();
    let auth::Challenge::Md5V2 { nonce } = auth::parse_challenge(&challenge).unwrap() else {
        panic!("expected v2 challenge");
    };
    peer.send(
        MD_AUTHEN_RESPONSE,
        &proto::authen_response(&auth::answer_md5_v2(&mobile, nonce)),
    )
    .await;
    assert_eq!(
        proto::decode_authen_result(&peer.expect(HU_AUTHEN_RESULT).await),
        Some(true)
    );
    peer.expect(HU_VIDEO_ENCODER_INIT).await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn carwith_41_accepts_early_md_authen_result_before_md_info() {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use openlife_proto::ContentCipher;
    use rsa::{pkcs8::DecodePublicKey, Pkcs1v15Encrypt, RsaPublicKey};

    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let config = Config {
        version: (4, 1),
        dialect: openlife_hu::HandshakeDialect::CarWithEncrypted41,
        ..Config::default()
    };
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    peer.expect(HU_PROTOCOL_VERSION).await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    let mobile = proto::MobileIdentity {
        device: DeviceInfo {
            brand: "Redmi".into(),
            model: "diting".into(),
            ..Default::default()
        },
        sdk: "35".into(),
        ..Default::default()
    };
    peer.send(MD_INFO, &mobile.encode()).await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    peer.expect(HU_MD_AUTH_RESULT_ACK).await;
    let challenge = proto::decode_authen_request(&peer.expect(HU_AUTHEN_REQUEST).await)
        .unwrap()
        .to_owned();
    let auth::Challenge::Md5V2 { nonce } = auth::parse_challenge(&challenge).unwrap() else {
        panic!("expected v2 challenge");
    };
    peer.send(
        MD_AUTHEN_RESPONSE,
        &proto::authen_response(&auth::answer_md5_v2(&mobile, nonce)),
    )
    .await;
    assert_eq!(
        proto::decode_authen_result(&peer.expect(HU_AUTHEN_RESULT).await),
        Some(true)
    );
    peer.send(MD_RSA_KEY_REQUEST, &[]).await;
    let pub_body = peer.expect(HU_RSA_PUBLIC_KEY).await;
    let pub_b64 = proto::decode_crypto_payload(&pub_body).unwrap();
    let pub_key = RsaPublicKey::from_public_key_der(&BASE64.decode(pub_b64).unwrap()).unwrap();
    let seed = [0x22u8; 16];
    let encrypted_seed = pub_key
        .encrypt(&mut rand::thread_rng(), Pkcs1v15Encrypt, &seed)
        .unwrap();
    peer.send(
        MD_AES_SEED,
        &proto::crypto_payload(&BASE64.encode(encrypted_seed)),
    )
    .await;
    peer.expect(HU_AES_ACK).await;
    peer.send(MD_ENCRYPT_READY, &[]).await;

    let cipher = ContentCipher::new(seed.to_vec()).unwrap();
    let enc_init = peer.expect(HU_VIDEO_ENCODER_INIT).await;
    assert_eq!(
        proto::checked_video_encoder_info(&cipher.decrypt(&enc_init).unwrap()),
        Some(Config::default().video)
    );
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &cipher.encrypt(&proto::video_encoder_info(Config::default().video)),
    )
    .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    assert!(matches!(
        peer.events.recv().await,
        Some(Event::Ready { .. })
    ));
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn honda_20772104_queries_data_subscribe_before_hu_info_and_statistic_info() {
    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let config = Config::honda_20772104_sample();
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    assert_eq!(
        proto::decode_protocol_version(&peer.expect(HU_PROTOCOL_VERSION).await),
        (2, 0)
    );
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    assert_eq!(
        proto::decode_data_subscribe(&peer.expect(HU_DATA_SUBSCRIBE).await),
        vec![0]
    );

    let mobile = proto::MobileIdentity {
        device: DeviceInfo {
            brand: "Xiaomi".into(),
            model: "22081212C".into(),
            ..Default::default()
        },
        sdk: "35".into(),
        ..Default::default()
    };
    peer.send(MD_INFO, &mobile.encode()).await;
    let stat_body = peer.expect(HU_STATISTIC_INFO).await;
    let stat = proto::decode_statistic_info(&stat_body);
    assert_eq!(stat.channel, "20772104");
    assert_eq!(stat.version_name, "1.1.0");
    let info_body = peer.expect(HU_INFO).await;
    let info = proto::decode_hu_info(&info_body);
    assert!(info.manufacturer.is_empty());
    assert!(info.model.is_empty());

    let challenge = proto::decode_authen_request(&peer.expect(HU_AUTHEN_REQUEST).await)
        .unwrap()
        .to_owned();
    let auth::Challenge::Md5V2 { nonce } = auth::parse_challenge(&challenge).unwrap() else {
        panic!("expected v2 challenge");
    };
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.send(
        MD_AUTHEN_RESPONSE,
        &proto::authen_response(&auth::answer_md5_v2(&mobile, nonce)),
    )
    .await;
    assert_eq!(
        proto::decode_authen_result(&peer.expect(HU_AUTHEN_RESULT).await),
        Some(true)
    );
    assert_eq!(
        proto::checked_video_encoder_info(&peer.expect(HU_VIDEO_ENCODER_INIT).await),
        Some(VideoEncoderInfo {
            width: 1024,
            height: 768,
            frame_rate: 30,
        })
    );
    drop(peer.commands);
    peer.task.await.unwrap().unwrap_err();
}

#[tokio::test]
async fn decrypted_trace_captures_rx_and_tx_on_encrypted_41() {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use openlife_proto::ContentCipher;
    use rsa::{pkcs8::DecodePublicKey, Pkcs1v15Encrypt, RsaPublicKey};

    let (io, hu) = duplex(STREAM_CAPACITY);
    let (commands, rx) = mpsc::channel(4);
    let (tx, events) = mpsc::unbounded_channel();
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    let config = Config {
        version: (4, 1),
        dialect: openlife_hu::HandshakeDialect::CarWithEncrypted41,
        trace: Some(trace_tx),
        ..Config::default()
    };
    let task = tokio::spawn(run(Queued(hu, None), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    peer.expect(HU_PROTOCOL_VERSION).await;
    peer.send(
        MATCH_STATUS,
        &proto::protocol_version_match_status(proto::MATCH),
    )
    .await;
    let mobile = proto::MobileIdentity {
        device: DeviceInfo {
            brand: "Redmi".into(),
            model: "diting".into(),
            ..Default::default()
        },
        sdk: "35".into(),
        ..Default::default()
    };
    peer.send(MD_INFO, &mobile.encode()).await;
    peer.expect(HU_STATISTIC_INFO).await;
    peer.expect(HU_INFO).await;
    let challenge = proto::decode_authen_request(&peer.expect(HU_AUTHEN_REQUEST).await)
        .unwrap()
        .to_owned();
    let auth::Challenge::Md5V2 { nonce } = auth::parse_challenge(&challenge).unwrap() else {
        panic!("expected v2 challenge");
    };
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.expect(HU_MD_AUTH_RESULT_ACK).await;
    peer.send(
        MD_AUTHEN_RESPONSE,
        &proto::authen_response(&auth::answer_md5_v2(&mobile, nonce)),
    )
    .await;
    peer.expect(HU_AUTHEN_RESULT).await;
    peer.send(MD_RSA_KEY_REQUEST, &[]).await;
    let pub_body = peer.expect(HU_RSA_PUBLIC_KEY).await;
    let pub_b64 = proto::decode_crypto_payload(&pub_body).unwrap();
    let pub_key = RsaPublicKey::from_public_key_der(&BASE64.decode(pub_b64).unwrap()).unwrap();
    let seed = [0x33u8; 16];
    let encrypted_seed = pub_key
        .encrypt(&mut rand::thread_rng(), Pkcs1v15Encrypt, &seed)
        .unwrap();
    peer.send(
        MD_AES_SEED,
        &proto::crypto_payload(&BASE64.encode(encrypted_seed)),
    )
    .await;
    peer.expect(HU_AES_ACK).await;
    peer.send(MD_ENCRYPT_READY, &[]).await;

    let cipher = ContentCipher::new(seed.to_vec()).unwrap();
    peer.expect(HU_VIDEO_ENCODER_INIT).await;
    let expected_video = proto::video_encoder_info(Config::default().video);
    peer.send(VIDEO_ENCODER_INIT_DONE, &cipher.encrypt(&expected_video))
        .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    peer.events.recv().await;
    let mic = [1, 2, 3, 4];
    peer.commands
        .send(Command::RawFrame(Chunk {
            channel: frame::VR,
            body: frame::encode(frame::VR, VR_MIC_DATA, 1234, &mic),
        }))
        .await
        .unwrap();
    let chunk = frame::read_chunk(&mut peer.io).await.unwrap().unwrap();
    assert_eq!(chunk.channel, frame::VR);
    assert_eq!(
        chunk.body,
        frame::encode(frame::VR, VR_MIC_DATA, 1234, &cipher.encrypt(&mic))
    );
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();

    let mut entries = Vec::new();
    while let Ok(entry) = trace_rx.try_recv() {
        entries.push(entry);
    }
    assert!(entries
        .iter()
        .any(|e| e.direction == openlife_hu::TraceDirection::Tx
            && e.service_type == HU_VIDEO_ENCODER_INIT
            && e.body == expected_video));
    assert!(entries
        .iter()
        .any(|e| e.direction == openlife_hu::TraceDirection::Rx
            && e.service_type == VIDEO_ENCODER_INIT_DONE
            && e.body == expected_video));
    assert!(entries
        .iter()
        .any(|e| e.direction == openlife_hu::TraceDirection::Tx
            && e.channel == frame::VR
            && e.service_type == VR_MIC_DATA
            && e.timestamp_ms == Some(1234)
            && e.body == mic));
}

#[tokio::test]
async fn vehicle_commands_send_on_channel_7_and_bt_features_encode() {
    let config = Config {
        bt_features: Some(BtFeatureConfig {
            audio_support: false,
            name: "CarLife_PC".into(),
            mac: "00:11:22:33:44:55".into(),
        }),
        ..Config::default().with_aoa_features()
    };
    let (io, hu) = duplex(64 * 1024);
    let (commands, rx) = mpsc::channel(8);
    let (tx, events) = mpsc::unbounded_channel();
    let task = tokio::spawn(run(Multiplexed(hu), config, rx, move |event| {
        tx.send(event).unwrap()
    }));
    let mut peer = Peer {
        io,
        commands,
        events,
        task,
    };
    assert_eq!(
        proto::decode_protocol_version(&peer.expect(HU_PROTOCOL_VERSION).await),
        (4, 2)
    );
    let answer = peer.challenge().await;
    peer.send(MD_AUTHEN_RESULT, &proto::authen_result(true))
        .await;
    peer.send(FEATURE_CONFIG_REQUEST, &[]).await;
    let fcl = proto::decode_feature_config_list(&peer.expect(HU_FEATURE_CONFIG_RESPONSE).await);
    assert!(fcl.features.contains(&("USB_MTU".into(), 16384)));
    assert!(fcl.features.contains(&("CONNECT_TYPE".into(), 2)));
    assert_eq!(fcl.hu_bt_audio_support, Some(false));
    assert_eq!(fcl.hu_bt_name.as_deref(), Some("CarLife_PC"));
    assert_eq!(fcl.hu_bt_mac.as_deref(), Some("00:11:22:33:44:55"));

    peer.send(MD_AUTHEN_RESPONSE, &proto::authen_response(&answer))
        .await;
    peer.expect(HU_AUTHEN_RESULT).await;
    peer.expect(HU_VIDEO_ENCODER_INIT).await;
    peer.send(
        VIDEO_ENCODER_INIT_DONE,
        &proto::video_encoder_info(Config::default().video),
    )
    .await;
    peer.expect(HU_VIDEO_ENCODER_START).await;
    let Some(Event::Ready { .. }) = peer.events.recv().await else {
        panic!("expected Ready");
    };

    peer.commands
        .send(Command::Vehicle(VehicleData::Speed(Speed {
            speed: 72,
            timestamp_ms: Some(1_700_000_123),
        })))
        .await
        .unwrap();
    let speed_chunk = frame::read_chunk(&mut peer.io).await.unwrap().unwrap();
    assert_eq!(speed_chunk.channel, frame::VEHICLE);
    let speed_msg = frame::decode(speed_chunk.channel, &speed_chunk.body).unwrap();
    assert_eq!(speed_msg.service_type, HU_CAR_VELOCITY);
    assert_eq!(
        VehicleData::decode(HU_CAR_VELOCITY, &speed_msg.body),
        Some(VehicleData::Speed(Speed {
            speed: 72,
            timestamp_ms: Some(1_700_000_123),
        }))
    );

    peer.commands.send(Command::Gear(4)).await.unwrap();
    let gear_chunk = frame::read_chunk(&mut peer.io).await.unwrap().unwrap();
    assert_eq!(gear_chunk.channel, frame::VEHICLE);
    let gear_msg = frame::decode(gear_chunk.channel, &gear_chunk.body).unwrap();
    assert_eq!(gear_msg.service_type, HU_CAR_DATA_GEAR);
    assert_eq!(proto::decode_gear(&gear_msg.body), Some(4));

    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

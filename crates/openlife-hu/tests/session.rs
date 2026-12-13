use openlife_hu::{run, Command, Config, Event};
use openlife_proto::{
    auth, frame, proto, service::*, transport::Multiplexed, DeviceInfo, InputEvent,
    VideoEncoderInfo,
};
use tokio::{
    io::{duplex, AsyncWriteExt, DuplexStream},
    sync::mpsc,
    task::JoinHandle,
};

struct Peer {
    io: DuplexStream,
    commands: mpsc::Sender<Command>,
    events: mpsc::UnboundedReceiver<Event>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Peer {
    async fn start() -> Self {
        let (io, hu) = duplex(4096);
        let (commands, rx) = mpsc::channel(4);
        let (tx, events) = mpsc::unbounded_channel();
        let config = Config {
            features: &[("test", 1)],
            ..Default::default()
        };
        let task = tokio::spawn(run(Multiplexed(hu), config, rx, move |event| {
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

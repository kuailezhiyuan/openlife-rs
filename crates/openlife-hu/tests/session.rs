use openlife_hu::{run, Command, Config, Event};
use openlife_proto::{
    auth, frame, proto,
    service::*,
    transport::{Multiplexed, Sender, Transport},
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
            features: &[("test", 1)],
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
    for index in 0..12 {
        assert!(
            matches!(peer.events.recv().await, Some(Event::Video { data, .. }) if data == [index])
        );
    }
    drop(peer.commands);
    peer.task.await.unwrap().unwrap();
}

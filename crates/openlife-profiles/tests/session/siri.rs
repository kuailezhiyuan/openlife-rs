use super::*;
use openlife_md::link::Event;
use openlife_md::{
    AssistantCommand::*,
    AudioCommand,
    HostCommand::{Assistant, Audio},
};
use std::sync::Mutex;
use tokio::sync::mpsc;

struct SpeechHost {
    connected: mpsc::UnboundedSender<SessionHandle>,
    outlet: Arc<openlife_md::outlet::Outlet>,
    controls: Mutex<Vec<proto::ModuleControl>>,
    presses: Mutex<Vec<Command>>,
    mic: Mutex<Vec<u8>>,
}

impl Delegate for SpeechHost {
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        Host.behavior()
    }
    fn connected(&self, session: SessionHandle) {
        self.connected.send(session).unwrap();
    }
    fn event(&self, event: Event) {
        if let Event::ModuleControl(control) = event {
            self.controls.lock().unwrap().push(control);
        }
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

impl Input for SpeechHost {
    fn press(&self, command: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        self.presses.lock().unwrap().push(command);
        Box::pin(async { Ok(()) })
    }
}

impl Voice for SpeechHost {
    fn mic(&self, pcm: &[u8]) {
        self.mic.lock().unwrap().extend(pcm);
    }
}

async fn replay<F: Future<Output = ()>>(
    channel: &str,
    drive: impl FnOnce(DuplexStream, SessionHandle, Arc<SpeechHost>) -> F,
) {
    let (connected, mut handles) = mpsc::unbounded_channel();
    let host = Arc::new(SpeechHost {
        connected,
        outlet: Default::default(),
        controls: Mutex::default(),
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
        report: Default::default(),
    };
    let (device, mut hu) = tokio::io::duplex(4096);
    let peer = async {
        send(&mut hu, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        for service in [MATCH_STATUS, FOREGROUND, SCREEN_ON, MD_INFO] {
            expect(&mut hu, service).await;
        }
        let mut stats = Vec::new();
        proto::put_str(&mut stats, 4, channel);
        send(&mut hu, HU_STATISTIC_INFO, &stats).await;
        for service in [
            MD_AUTHEN_RESULT,
            FEATURE_CONFIG_REQUEST,
            CAR_DATA_SUBSCRIBE,
            MODULE_STATUS,
        ] {
            expect(&mut hu, service).await;
        }
        drive(hu, handles.recv().await.unwrap(), host.clone()).await;
    };
    let machine = Machine::default();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(session::run(device, &machine, None, &ports), peer)
    })
    .await
    .expect("Siri replay timed out");
    result.unwrap();
}

async fn mic_block(hu: &mut DuplexStream, bytes: &[u8]) {
    send(hu, VR_MIC_DATA, bytes).await;
    send(hu, HU_GO_TO_FOREGROUND, &[]).await;
    expect(hu, GO_TO_FOREGROUND_RESPONSE).await;
}

#[tokio::test(start_paused = true)]
async fn only_honda_maps_vr_start_to_the_voice_key_and_neither_opens_capture() {
    for (channel, count) in [("20772104", 2), ("20772105", 1)] {
        replay(channel, |mut hu, _session, host| async move {
            for state in [1, 0] {
                send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, state]).await;
            }
            send(&mut hu, TOUCH_HARD_KEY, &[8, 0x21]).await;
            mic_block(&mut hu, &[1, 2]).await;
            assert_eq!(
                *host.controls.lock().unwrap(),
                [1, 0].map(|state| proto::ModuleControl { module: 4, state })
            );
            assert_eq!(*host.presses.lock().unwrap(), vec![Command::Siri; count]);
            assert!(host.mic.lock().unwrap().is_empty());
        })
        .await;
    }
}

async fn status(hu: &mut DuplexStream, state: i32) {
    assert_eq!(
        expect(hu, MODULE_STATUS).await,
        proto::module_status(4, state)
    );
}

async fn start(hu: &mut DuplexStream) {
    status(hu, 1).await;
    assert!(expect(hu, MIC_RECOG_START).await.is_empty());
}

async fn reply(hu: &mut DuplexStream) {
    assert!(expect(hu, MIC_RECORD_END).await.is_empty());
    assert_eq!(expect(hu, VR_INIT).await, proto::media_init(16_000, 1));
}

async fn stop(hu: &mut DuplexStream) {
    assert!(expect(hu, VR_STOP).await.is_empty());
    status(hu, 0).await;
}

#[tokio::test(start_paused = true)]
async fn default_ch5_reply_waits_for_mic_end_and_stop_without_opening_navigation() {
    replay("20772104", |mut hu, session, host| async move {
        session.try_send(Assistant(Listen)).unwrap();
        session.try_send(Assistant(Listen)).unwrap();
        start(&mut hu).await;
        mic_block(&mut hu, &[1, 2]).await;
        assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
        session.try_send(Assistant(Reply)).unwrap();
        reply(&mut hu).await;
        // The second captured turn saw VR=0 while the reply was still playing.
        send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 0]).await;
        mic_block(&mut hu, &[3, 4]).await;
        assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
        for timestamp_ms in [0, 20] {
            session
                .try_send(Assistant(Data {
                    timestamp_ms,
                    data: vec![55; 640],
                }))
                .unwrap();
        }
        session.try_send(Assistant(End)).unwrap();
        for timestamp in [0, 20] {
            let chunk = frame::read_chunk(&mut hu).await.unwrap().unwrap();
            assert_eq!(chunk.channel, 5);
            let packet = frame::decode(chunk.channel, &chunk.body).unwrap();
            assert_eq!(packet.service_type, VR_DATA);
            assert_eq!(packet.timestamp_ms, Some(timestamp));
            assert_eq!(packet.body, [55; 640]);
        }
        stop(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn ch5_fast_reply_without_recorder_fences_implicit_mic_and_reopens_capture() {
    replay("20772104", |mut hu, session, host| async move {
        for intent in [
            Reply,
            Reply,
            Data {
                timestamp_ms: 0,
                data: vec![22; 640],
            },
            Listen,
            End,
            End,
        ] {
            session.try_send(Assistant(intent)).unwrap();
        }
        status(&mut hu, 1).await;
        reply(&mut hu).await;
        assert_eq!(expect(&mut hu, VR_DATA).await, [22; 640]);
        stop(&mut hu).await;
        start(&mut hu).await;
        assert!(expect(&mut hu, MIC_RECORD_END).await.is_empty());
        status(&mut hu, 0).await;
        mic_block(&mut hu, &[9, 10]).await;
        assert!(host.mic.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn generic_ignores_assistant_intents_and_raw_audio_stays_independent_on_both_profiles() {
    for channel in ["20772104", "20772105"] {
        replay(channel, |mut hu, session, host| async move {
            if channel == "20772105" {
                for intent in [Listen, Reply, End] {
                    session.try_send(Assistant(intent)).unwrap();
                }
            }
            session.try_send(Audio(AudioCommand::MicStart)).unwrap();
            session
                .try_send(Audio(AudioCommand::VrInit {
                    rate: 24000,
                    channels: 1,
                }))
                .unwrap();
            expect(&mut hu, MIC_RECOG_START).await;
            assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(24000, 1));
            mic_block(&mut hu, &[1, 2]).await;
            assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn after_cancellation_late_reply_pcm_is_discarded_and_calls_remain_duplex() {
    use openlife_md::Voice;
    replay("20772104", |mut hu, session, host| async move {
        session.try_send(Assistant(Reply)).unwrap();
        status(&mut hu, 1).await;
        reply(&mut hu).await;
        session.try_send(Assistant(End)).unwrap();
        session
            .try_send(Assistant(Data {
                timestamp_ms: 20,
                data: vec![77; 640],
            }))
            .unwrap();
        stop(&mut hu).await;
        let sink = host.outlet.sink();
        sink.voice(Voice::Format {
            rate: 24000,
            channels: 1,
        });
        expect(&mut hu, MIC_RECOG_START).await;
        expect(&mut hu, VR_MODULE_STATUS).await;
        status(&mut hu, 1).await;
        assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(24000, 1));
        sink.voice(Voice::Pcm {
            timestamp_ms: 0,
            data: vec![1, 2],
        });
        assert_eq!(expect(&mut hu, VR_DATA).await, [1, 2]);
        mic_block(&mut hu, &[3, 4]).await;
        assert_eq!(*host.mic.lock().unwrap(), [3, 4]);
    })
    .await;
}

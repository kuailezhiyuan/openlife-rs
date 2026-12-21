mod assistant;
mod calls;
mod independent;
mod native;
mod vr;

use super::*;
use crate::{
    AssistantCommand::{self, *},
    AssistantMode, AudioProfile, CallMode,
    HostCommand::Assistant,
};
use futures_util::FutureExt;
use std::io::ErrorKind;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::error::TrySendError;

fn pcm() -> AssistantCommand {
    Data {
        timestamp_ms: 20,
        data: vec![2, 3],
    }
}

struct TestBehavior {
    standard: StandardBehavior,
    profile: Arc<Mutex<AudioProfile>>,
    vr_reports: Arc<Mutex<Vec<std::time::Instant>>>,
}

impl SessionBehavior for TestBehavior {
    fn handshake(&mut self, event: crate::HandshakeEvent<'_>) -> Vec<crate::HandshakeStep> {
        self.standard.handshake(event)
    }

    fn subscriptions(&self) -> crate::Subscriptions {
        self.standard.subscriptions()
    }

    fn vr_running_reported(&mut self, now: std::time::Instant) {
        self.vr_reports.lock().unwrap().push(now);
    }

    fn audio_profile(&self) -> AudioProfile {
        *self.profile.lock().unwrap()
    }

    fn on_event(&mut self, now: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
        self.standard.on_event(now, event)
    }

    fn next_deadline(&self) -> Option<std::time::Instant> {
        self.standard.next_deadline()
    }
}

#[derive(Default)]
struct Host {
    audio: Mutex<Option<SessionHandle>>,
    outlet: Arc<Outlet>,
    pre_submit: bool,
    states: Mutex<Vec<crate::SessionState>>,
    releases: Mutex<usize>,
    calls: Mutex<Vec<Option<CallMode>>>,
    turns: Mutex<Vec<Option<crate::AssistantState>>>,
    profile: Arc<Mutex<AudioProfile>>,
    vr_reports: Arc<Mutex<Vec<std::time::Instant>>>,
}

impl Delegate for Host {
    fn behavior(&self) -> Box<dyn SessionBehavior> {
        Box::new(TestBehavior {
            standard: StandardBehavior::default(),
            profile: self.profile.clone(),
            vr_reports: self.vr_reports.clone(),
        })
    }

    fn connected(&self, session: SessionHandle) {
        if self.pre_submit {
            session
                .try_send(Assistant(Start { microphone: false }))
                .unwrap();
            session.try_send(Assistant(Reply)).unwrap();
            session.try_send(Assistant(pcm())).unwrap();
        }
        *self.audio.lock().unwrap() = Some(session);
    }

    fn state_changed(&self, state: crate::SessionState) {
        self.states.lock().unwrap().push(state);
    }
    fn call_changed(&self, mode: Option<CallMode>) {
        self.calls.lock().unwrap().push(mode);
    }
    fn assistant_changed(&self, state: Option<crate::AssistantState>) {
        self.turns.lock().unwrap().push(state);
    }
    fn voice_released(&self) {
        *self.releases.lock().unwrap() += 1;
    }
    fn session(&self, up: bool) {
        if !up {
            assert!(self.control().closed().now_or_never().is_some());
        }
    }
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> crate::machine::ScreenOverride {
        Default::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        Default::default()
    }
}

impl Host {
    fn with_call_mode(call: CallMode) -> Self {
        Self::with_profile(AudioProfile {
            call,
            ..Default::default()
        })
    }

    fn with_assistant_mode(assistant: AssistantMode) -> Self {
        Self::with_profile(AudioProfile {
            assistant,
            ..Default::default()
        })
    }

    fn with_profile(profile: AudioProfile) -> Self {
        Self {
            profile: Arc::new(Mutex::new(profile)),
            ..Self::default()
        }
    }

    fn control(&self) -> SessionHandle {
        self.audio.lock().unwrap().clone().unwrap()
    }

    async fn connect<F: std::future::Future<Output = ()>>(
        &self,
        capacity: usize,
        drive: impl FnOnce(Car, SessionHandle, Arc<Mic>) -> F,
    ) -> Result<()> {
        self.connect_with(capacity, Multiplexed, drive).await
    }

    async fn connect_with<T: Transport, F: std::future::Future<Output = ()>>(
        &self,
        capacity: usize,
        transport: impl FnOnce(DuplexStream) -> T,
        drive: impl FnOnce(Car, SessionHandle, Arc<Mic>) -> F,
    ) -> Result<()> {
        let (device, pipe) = tokio::io::duplex(capacity);
        let settings = Machine::default();
        let mic = Mic::new();
        let mut ports = ports(
            self.outlet.clone(),
            self,
            home(),
            Arc::new(Report::new()),
            no_location(),
        );
        ports.voice = mic.clone();
        let peer = async { drive(Car { pipe }, self.control(), mic).await };
        tokio::time::timeout(Duration::from_secs(4), async {
            let (result, ()) = tokio::join!(biased; run_transport(transport(device), &settings, None, &ports), peer);
            result
        })
        .await
        .expect("audio session made progress")
    }
}

async fn mic_block(car: &mut Car, bytes: &[u8]) {
    car.send(VR_MIC_DATA, bytes).await;
    car.send(HU_GO_TO_FOREGROUND, &[]).await;
    car.expect(GO_TO_FOREGROUND_RESPONSE).await;
}

#[tokio::test(start_paused = true)]
async fn capture_alone_delimits_mic_delivery_without_starting_vr() {
    let host = Host::default();
    host.connect(65536, |mut car, audio, mic| async move {
        car.greet(1).await;
        car.expect(MODULE_STATUS).await;
        mic_block(&mut car, &[1, 2]).await;
        assert!(mic.heard.lock().unwrap().is_empty());
        audio.send(HostCommand::Microphone(true)).await.unwrap();
        car.expect(MODULE_STATUS).await;
        assert!(car.expect(MIC_RECOG_START).await.body.is_empty());
        mic_block(&mut car, &[3, 4]).await;
        assert_eq!(mic.next_block().await, [3, 4]);
        audio.send(HostCommand::Microphone(false)).await.unwrap();
        assert!(car.expect(MIC_RECORD_END).await.body.is_empty());
        car.expect(MODULE_STATUS).await;
        mic_block(&mut car, &[5, 6]).await;
        assert_eq!(*mic.heard.lock().unwrap(), [3, 4]);
        car.expect_silence(Duration::from_millis(50)).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn half_duplex_capture_releases_before_reply_and_waits_for_pcm() {
    for (mode, releases) in [
        (AssistantMode::TtsHalfDuplex, 1),
        (AssistantMode::VrHalfDuplex, 2),
    ] {
        let host = &Host::with_assistant_mode(mode);
        host.connect(frame::OUTER_HEAD, |mut car, audio, mic| async move {
            car.greet(1).await;
            car.expect(MODULE_STATUS).await;
            audio
                .try_send(Assistant(Start { microphone: false }))
                .unwrap();
            car.expect_silence(Duration::from_millis(20)).await;
            audio.try_send(Assistant(Microphone(true))).unwrap();
            car.expect(MIC_RECOG_START).await;
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, proto::VR_RUNNING)
            );
            mic_block(&mut car, &[3, 4]).await;
            assert_eq!(mic.next_block().await, [3, 4]);
            audio.try_send(Assistant(Reply)).unwrap();
            car.expect(MIC_RECORD_END).await;
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
            );
            car.expect_silence(Duration::from_millis(20)).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
            audio.try_send(Assistant(pcm())).unwrap();
            if mode == AssistantMode::VrHalfDuplex {
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_status(proto::VR_MODULE, proto::VR_RUNNING)
                );
                assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(16_000, 1));
                car.expect(VR_DATA).await;
            } else {
                car.expect(MODULE_STATUS).await;
                car.expect(NAVI_TTS_INIT).await;
                car.expect(NAVI_TTS_DATA).await;
            }
            mic_block(&mut car, &[1, 2]).await;
            assert_eq!(*mic.heard.lock().unwrap(), [3, 4]);
            audio.try_send(Assistant(ReplyEnded)).unwrap();
            if mode == AssistantMode::VrHalfDuplex {
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
                );
                let idle = Instant::now();
                car.expect_silence(Duration::from_millis(1900)).await;
                car.expect(VR_STOP).await;
                assert_eq!(idle.elapsed(), Duration::from_secs(2));
                car.expect(VR_AUDIO_INTERRUPT).await;
            } else {
                car.expect(NAVI_TTS_END).await;
                car.expect(MODULE_STATUS).await;
            }
            car.expect_silence(Duration::from_millis(20)).await;
            assert_eq!(*host.releases.lock().unwrap(), releases);
            assert!(!host.turns.lock().unwrap().contains(&None));
            audio.try_send(Assistant(End)).unwrap();
            car.expect_silence(Duration::from_millis(20)).await;
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
            assert_eq!(*host.releases.lock().unwrap(), releases);
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_pcm_queue_returns_stop_for_ordered_retry() {
    Host::with_assistant_mode(AssistantMode::VrHalfDuplex)
        .connect(65536, |mut car, audio, _| async move {
            car.introduce("20062100").await;
            audio
                .send(Assistant(Start { microphone: false }))
                .await
                .unwrap();
            audio.send(Assistant(Reply)).await.unwrap();
            audio.send(Assistant(pcm())).await.unwrap();
            car.expect(MODULE_STATUS).await;
            car.expect(VR_INIT).await;
            car.expect(VR_DATA).await;
            for i in 0..8 {
                audio
                    .try_send(Assistant(Data {
                        timestamp_ms: i,
                        data: vec![i as u8, 0],
                    }))
                    .unwrap();
            }
            let Err(TrySendError::Full(stop)) = audio.try_send(Assistant(End)) else {
                panic!("STOP must be returned for retry");
            };
            assert_eq!(stop, Assistant(End));
            audio.send(stop).await.unwrap();
            for i in 0..8 {
                let data = car.expect(VR_DATA).await;
                assert_eq!(data.timestamp_ms, Some(i));
                assert_eq!(data.body, [i as u8, 0]);
            }
            car.expect(MODULE_STATUS).await;
            car.expect(VR_STOP).await;
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_start_reports_the_write_error_and_retires_queued_commands() {
    let host = Host::default();
    let result = host
        .connect(frame::OUTER_HEAD, |mut car, audio, mic| async move {
            car.greet(1).await;
            car.expect(MODULE_STATUS).await;
            audio.try_send(HostCommand::Microphone(true)).unwrap();
            audio.try_send(HostCommand::Microphone(false)).unwrap();
            car.expect(MODULE_STATUS).await;
            // One byte consumed from the outer header. The inner frame cannot fit.
            car.pipe.read_exact(&mut [0]).await.unwrap();
            assert!(audio.closed().now_or_never().is_none());
            drop(car);
            audio.closed().await;
            assert!(mic.heard.lock().unwrap().is_empty());
        })
        .await;
    let error = result.unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        ErrorKind::BrokenPipe
    );
    assert!(error.to_string().contains("0x00010024"));
    let stale = host.control();
    host.connect(65536, |mut car, current, _| async move {
        assert_eq!(
            stale.try_send(HostCommand::Microphone(true)),
            Err(TrySendError::Closed(HostCommand::Microphone(true)))
        );
        assert_eq!(
            stale
                .send(HostCommand::Microphone(false))
                .await
                .unwrap_err()
                .0,
            HostCommand::Microphone(false)
        );
        car.greet(1).await;
        car.expect(MODULE_STATUS).await;
        current.send(HostCommand::Microphone(true)).await.unwrap();
        car.expect(MODULE_STATUS).await;
        car.expect(MIC_RECOG_START).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn independent_voice_keeps_the_1500_ms_prompt_timeout() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        session.send(HostCommand::Microphone(true)).await.unwrap();
        car.expect(MODULE_STATUS).await;
        car.expect(MIC_RECOG_START).await;
        sink.navi(Navi::Format {
            rate: 16000,
            channels: 1,
        });
        sink.navi(Navi::Pcm {
            timestamp_ms: 0,
            data: vec![1, 2],
        });
        car.expect(NAVI_TTS_INIT).await;
        car.expect(NAVI_TTS_DATA).await;
        let last = Instant::now();
        car.expect(NAVI_TTS_END).await;
        assert_eq!(last.elapsed(), Duration::from_millis(1500));
        car.expect_silence(Duration::from_millis(700)).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn admission_only_senders_cannot_claim_write_completion() {
    struct QueueOnly;
    impl Sender for QueueOnly {
        async fn send(&mut self, _: frame::Chunk) -> std::io::Result<()> {
            panic!("a rejected command must never be queued");
        }
    }
    let error = QueueOnly
        .send_confirmed(frame::Chunk {
            channel: frame::CMD,
            body: frame::encode(frame::CMD, MIC_RECOG_START, 0, &[]),
        })
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}

#[tokio::test(start_paused = true)]
async fn navigation_end_extends_the_hold_and_same_format_resumes_without_init() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, _, _| async move {
        car.introduce("20062100").await;
        let format = || {
            sink.navi(Navi::Format {
                rate: 24_000,
                channels: 1,
            })
        };
        let packet = |n| {
            sink.navi(Navi::Pcm {
                timestamp_ms: 0,
                data: vec![n, 0],
            })
        };
        format();
        packet(1);
        car.expect(NAVI_TTS_INIT).await;
        car.expect(NAVI_TTS_DATA).await;
        car.expect_silence(Duration::from_millis(250)).await;
        sink.navi(Navi::Ended);
        car.expect_silence(Duration::from_millis(1300)).await;
        format();
        car.expect_silence(Duration::from_millis(250)).await;
        packet(2);
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [2, 0]);
        let last = Instant::now();
        car.expect(NAVI_TTS_END).await;
        assert_eq!(last.elapsed(), Duration::from_millis(1500));
    })
    .await
    .unwrap();
}

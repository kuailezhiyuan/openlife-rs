mod independent;

use super::*;
use crate::{AudioCommand::*, HostCommand::Audio, VrStatus};
use futures_util::FutureExt;
use std::io::ErrorKind;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::error::TrySendError;

#[derive(Default)]
struct Host {
    audio: Mutex<Option<SessionHandle>>,
    outlet: Arc<Outlet>,
    pre_submit: bool,
    states: Mutex<Vec<crate::SessionState>>,
    releases: Mutex<usize>,
}

impl Delegate for Host {
    fn connected(&self, session: SessionHandle) {
        if self.pre_submit {
            session
                .try_send(Audio(VrInit {
                    rate: 16000,
                    channels: 1,
                }))
                .unwrap();
        }
        *self.audio.lock().unwrap() = Some(session);
    }

    fn state_changed(&self, state: crate::SessionState) {
        self.states.lock().unwrap().push(state);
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
        mic_block(&mut car, &[1, 2]).await;
        assert!(mic.heard.lock().unwrap().is_empty());
        audio.send(Audio(MicStart)).await.unwrap();
        assert!(car.expect(MIC_RECOG_START).await.body.is_empty());
        mic_block(&mut car, &[3, 4]).await;
        assert_eq!(mic.next_block().await, [3, 4]);
        audio.send(Audio(MicEnd)).await.unwrap();
        assert!(car.expect(MIC_RECORD_END).await.body.is_empty());
        mic_block(&mut car, &[5, 6]).await;
        assert_eq!(*mic.heard.lock().unwrap(), [3, 4]);
        car.expect_silence(Duration::from_millis(50)).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn playback_excludes_outlet_voice_without_opening_the_mic() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, audio, mic| async move {
        car.introduce("20062100").await;
        audio
            .send(Audio(VrInit {
                rate: 24000,
                channels: 1,
            }))
            .await
            .unwrap();
        assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(24000, 1));
        sink.voice(Voice::Format {
            rate: 16000,
            channels: 1,
        });
        sink.voice(Voice::Pcm {
            timestamp_ms: 1,
            data: vec![7, 8],
        });
        sink.voice(Voice::Ended);
        car.expect_silence(Duration::from_millis(10)).await;
        mic_block(&mut car, &[1, 2]).await;
        assert!(mic.heard.lock().unwrap().is_empty());
        audio
            .send(Audio(VrData {
                timestamp_ms: 1234,
                data: vec![3, 4],
            }))
            .await
            .unwrap();
        let data = car.expect(VR_DATA).await;
        assert_eq!(data.timestamp_ms, Some(1234));
        assert_eq!(data.body, [3, 4]);
        audio.send(Audio(VrStop)).await.unwrap();
        assert!(car.expect(VR_STOP).await.body.is_empty());
        car.expect_silence(Duration::from_millis(50)).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn invalid_formats_and_oversized_pcm_do_not_abort_later_commands() {
    Host::default()
        .connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            for (rate, channels) in [(0, 1), (16000, 0), (u32::MAX, 1)] {
                session.try_send(Audio(VrInit { rate, channels })).unwrap();
            }
            session
                .try_send(Audio(VrData {
                    timestamp_ms: 0,
                    data: vec![0; frame::max_body(frame::VR) as usize + 1],
                }))
                .unwrap();
            session.try_send(Audio(VrStop)).unwrap();
            car.expect(VR_STOP).await;
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_first_audio_command_closes_an_open_outlet_player_before_taking_over() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, session, mic| async move {
        car.introduce("20062100").await;
        sink.voice(Voice::Format {
            rate: 16000,
            channels: 1,
        });
        for service in [MIC_RECOG_START, VR_MODULE_STATUS, MODULE_STATUS, VR_INIT] {
            car.expect(service).await;
        }
        session
            .send(Audio(VrInit {
                rate: 24000,
                channels: 1,
            }))
            .await
            .unwrap();
        for service in [VR_STOP, MIC_RECORD_END, VR_MODULE_STATUS, MODULE_STATUS] {
            car.expect(service).await;
        }
        assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(24000, 1));
        mic_block(&mut car, &[3, 4]).await;
        assert!(mic.heard.lock().unwrap().is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn mic_end_leaves_the_vr_module_running_until_explicitly_stopped() {
    Host::default()
        .connect(frame::OUTER_HEAD, |mut car, audio, mic| async move {
            car.greet(1).await;
            audio.try_send(Audio(MicStart)).unwrap();
            car.expect(MIC_RECOG_START).await;
            audio
                .try_send(Audio(SetVrModule(VrStatus::Running)))
                .unwrap();
            let status = proto::module_status(proto::VR_MODULE, proto::VR_RUNNING);
            assert_eq!(car.expect(VR_MODULE_STATUS).await.body, status);
            assert_eq!(car.expect(MODULE_STATUS).await.body, status);
            audio.try_send(Audio(MicEnd)).unwrap();
            car.expect(MIC_RECORD_END).await;
            mic_block(&mut car, &[1, 2]).await;
            assert!(mic.heard.lock().unwrap().is_empty());
            audio.try_send(Audio(SetVrModule(VrStatus::Idle))).unwrap();
            for service in [VR_MODULE_STATUS, MODULE_STATUS] {
                assert_eq!(
                    car.expect(service).await.body,
                    proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
                );
            }
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_full_pcm_queue_returns_stop_for_ordered_retry() {
    Host::default()
        .connect(65536, |mut car, audio, _| async move {
            car.introduce("20062100").await;
            audio
                .send(Audio(VrInit {
                    rate: 16000,
                    channels: 1,
                }))
                .await
                .unwrap();
            car.expect(VR_INIT).await;
            for i in 0..8 {
                audio
                    .try_send(Audio(VrData {
                        timestamp_ms: i,
                        data: vec![i as u8, 0],
                    }))
                    .unwrap();
            }
            let Err(TrySendError::Full(stop)) = audio.try_send(Audio(VrStop)) else {
                panic!("STOP must be returned for retry");
            };
            assert_eq!(stop, Audio(VrStop));
            audio.send(stop).await.unwrap();
            for i in 0..8 {
                let data = car.expect(VR_DATA).await;
                assert_eq!(data.timestamp_ms, Some(i));
                assert_eq!(data.body, [i as u8, 0]);
            }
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
            audio.try_send(Audio(MicStart)).unwrap();
            audio.try_send(Audio(MicEnd)).unwrap();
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
            stale.try_send(Audio(MicStart)),
            Err(TrySendError::Closed(Audio(MicStart)))
        );
        assert_eq!(
            stale.send(Audio(MicEnd)).await.unwrap_err().0,
            Audio(MicEnd)
        );
        car.greet(1).await;
        current.send(Audio(MicStart)).await.unwrap();
        car.expect(MIC_RECOG_START).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn independent_voice_keeps_the_700_ms_prompt_timeout() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        session.send(Audio(MicStart)).await.unwrap();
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
        assert_eq!(last.elapsed(), Duration::from_millis(700));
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

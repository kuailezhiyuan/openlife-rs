mod independent;

use super::*;
use crate::{AudioCommand::*, AudioControl, AudioMode, VrStatus};
use futures_util::FutureExt;
use std::io::ErrorKind;
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc::error::TrySendError, oneshot::error::TryRecvError};

#[derive(Default)]
struct Host {
    audio: Mutex<Option<AudioControl>>,
    outlet: Arc<Outlet>,
    pre_submit: bool,
    init: Mutex<Option<crate::AudioReceipt>>,
}

impl Delegate for Host {
    fn audio(&self, control: AudioControl) -> AudioMode {
        if self.pre_submit {
            *self.init.lock().unwrap() = Some(
                control
                    .try_submit(VrInit {
                        rate: 16000,
                        channels: 1,
                    })
                    .unwrap(),
            );
        }
        *self.audio.lock().unwrap() = Some(control);
        AudioMode::Controlled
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
    fn control(&self) -> AudioControl {
        self.audio.lock().unwrap().clone().unwrap()
    }

    async fn connect<F: std::future::Future<Output = ()>>(
        &self,
        capacity: usize,
        drive: impl FnOnce(Car, AudioControl, Arc<Mic>) -> F,
    ) -> Result<()> {
        self.connect_with(capacity, Multiplexed, drive).await
    }

    async fn connect_with<T: Transport, F: std::future::Future<Output = ()>>(
        &self,
        capacity: usize,
        transport: impl FnOnce(DuplexStream) -> T,
        drive: impl FnOnce(Car, AudioControl, Arc<Mic>) -> F,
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
        audio.execute(MicStart).await.unwrap();
        assert!(car.expect(MIC_RECOG_START).await.body.is_empty());
        mic_block(&mut car, &[3, 4]).await;
        assert_eq!(mic.next_block().await, [3, 4]);
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 0), (6, 0)])
        );
        audio.execute(MicEnd).await.unwrap();
        assert!(car.expect(MIC_RECORD_END).await.body.is_empty());
        mic_block(&mut car, &[5, 6]).await;
        assert_eq!(*mic.heard.lock().unwrap(), [3, 4]);
        car.expect_silence(Duration::from_millis(50)).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn playback_does_not_open_the_mic_and_excludes_outlet_voice() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, audio, mic| async move {
        car.introduce("20062100").await;
        sink.voice(Voice::Format {
            rate: 16000,
            channels: 1,
        });
        sink.voice(Voice::Pcm {
            timestamp_ms: 1,
            data: vec![7, 8],
        });
        sink.voice(Voice::Ended);
        audio
            .execute(VrInit {
                rate: 24000,
                channels: 1,
            })
            .await
            .unwrap();
        assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(24000, 1));
        mic_block(&mut car, &[1, 2]).await;
        assert!(mic.heard.lock().unwrap().is_empty());
        audio
            .execute(VrData {
                timestamp_ms: 1234,
                data: vec![3, 4],
            })
            .await
            .unwrap();
        let data = car.expect(VR_DATA).await;
        assert_eq!(data.timestamp_ms, Some(1234));
        assert_eq!(data.body, [3, 4]);
        assert_eq!(
            audio
                .execute(VrData {
                    timestamp_ms: 0,
                    data: vec![0; frame::max_body(frame::VR) as usize + 1]
                })
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        audio.execute(VrStop).await.unwrap();
        assert!(car.expect(VR_STOP).await.body.is_empty());
        car.expect_silence(Duration::from_millis(50)).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn mic_end_keeps_vr_running_through_the_initial_snapshot() {
    Host::default()
        .connect(frame::OUTER_HEAD, |mut car, audio, mic| async move {
            car.greet(1).await;
            let start = audio.try_submit(MicStart).unwrap();
            car.expect(MIC_RECOG_START).await;
            start.await.unwrap().unwrap();
            let mut running = audio.try_submit(SetVrModule(VrStatus::Running)).unwrap();
            let status = proto::module_status(proto::VR_MODULE, proto::VR_RUNNING);
            assert_eq!(car.expect(VR_MODULE_STATUS).await.body, status);
            assert_eq!(running.try_recv().unwrap_err(), TryRecvError::Empty);
            assert_eq!(car.expect(MODULE_STATUS).await.body, status);
            running.await.unwrap().unwrap();
            let end = audio.try_submit(MicEnd).unwrap();
            car.expect(MIC_RECORD_END).await;
            end.await.unwrap().unwrap();
            mic_block(&mut car, &[1, 2]).await;
            assert!(mic.heard.lock().unwrap().is_empty());
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 1), (6, 0)])
            );
            let idle = audio.try_submit(SetVrModule(VrStatus::Idle)).unwrap();
            for service in [VR_MODULE_STATUS, MODULE_STATUS] {
                assert_eq!(
                    car.expect(service).await.body,
                    proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
                );
            }
            idle.await.unwrap().unwrap();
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
                .execute(VrInit {
                    rate: 16000,
                    channels: 1,
                })
                .await
                .unwrap();
            car.expect(VR_INIT).await;
            let receipts: Vec<_> = (0..8)
                .map(|i| {
                    audio
                        .try_submit(VrData {
                            timestamp_ms: i,
                            data: vec![i as u8, 0],
                        })
                        .unwrap()
                })
                .collect();
            let Err(TrySendError::Full(stop)) = audio.try_submit(VrStop) else {
                panic!("STOP must be returned for retry");
            };
            assert_eq!(stop, VrStop);
            audio.execute(stop).await.unwrap();
            for (i, receipt) in receipts.into_iter().enumerate() {
                receipt.await.unwrap().unwrap();
                assert_eq!(car.expect(VR_DATA).await.timestamp_ms, Some(i as u32));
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
            let mut start = audio.try_submit(MicStart).unwrap();
            let queued = audio.try_submit(MicEnd).unwrap();
            // One byte consumed from the outer header. The inner frame cannot fit.
            car.pipe.read_exact(&mut [0]).await.unwrap();
            assert_eq!(start.try_recv().unwrap_err(), TryRecvError::Empty);
            drop(car);
            let error = start.await.unwrap().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::BrokenPipe);
            assert!(error.to_string().contains("0x00010024"));
            assert!(queued.await.is_err());
            audio.closed().await;
            assert!(mic.heard.lock().unwrap().is_empty());
        })
        .await;
    assert!(result.unwrap_err().is::<std::io::Error>());
    let stale = host.control();
    host.connect(65536, |mut car, current, _| async move {
        assert_eq!(
            stale.try_submit(MicStart).unwrap_err(),
            TrySendError::Closed(MicStart)
        );
        assert_eq!(
            stale.execute(MicEnd).await.unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        car.greet(1).await;
        current.execute(MicStart).await.unwrap();
        car.expect(MIC_RECOG_START).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancellation_before_greeting_releases_waiters_without_writing() {
    let host = Host::default();
    let ports = ports(
        host.outlet.clone(),
        &host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let settings = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let mut session = Box::pin(run(device, &settings, None, &ports));
    assert!(futures_util::poll!(&mut session).is_pending());
    let audio = host.control();
    let queued = audio.try_submit(MicStart).unwrap();
    assert!(futures_util::poll!(&mut session).is_pending());
    drop(session);
    audio.closed().await;
    assert!(queued.await.is_err());
    let mut car = Car { pipe };
    assert!(frame::read_chunk(&mut car.pipe).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn controlled_voice_keeps_the_700_ms_prompt_timeout() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, _, _| async move {
        car.introduce("20062100").await;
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

use super::*;
use openlife_proto::transport::WriteCompletion;
use std::io;
use tokio::sync::oneshot;

// The pipe observes admission order. Each confirmed frame has a separate
// gate representing its last byte reaching the local socket.
type Gate = oneshot::Sender<io::Result<()>>;

struct Gated<T>(T, mpsc::Sender<Gate>);

impl Transport for Gated<DuplexStream> {
    type Rx = Multiplexed<tokio::io::ReadHalf<DuplexStream>>;
    type Tx = Gated<Multiplexed<tokio::io::WriteHalf<DuplexStream>>>;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = Multiplexed(self.0).split();
        (rx, Gated(tx, self.1))
    }
}

impl<T: Sender> Sender for Gated<T> {
    async fn send(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        self.0.send(chunk).await
    }

    async fn send_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<()> {
        self.start_confirmed(chunk).await?.await
    }

    async fn start_confirmed(&mut self, chunk: frame::Chunk) -> io::Result<WriteCompletion> {
        let (gate, done) = oneshot::channel();
        self.send(chunk).await?;
        self.1.try_send(gate).unwrap();
        Ok(Box::pin(async move { done.await.unwrap() }))
    }
}

#[tokio::test(start_paused = true)]
async fn init_waits_for_md_info_and_stalled_vr_leaves_other_channels_live() {
    let host = &Host {
        pre_submit: true,
        ..Host::default()
    };
    let (tx, mut gates) = mpsc::channel(1);
    let sink = host.outlet.sink();
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, audio, mic| async move {
            let mut init = host.init.lock().unwrap().take().unwrap();
            car.greet(1).await;
            let info = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(600)).await;
            assert_eq!(init.try_recv().unwrap_err(), TryRecvError::Empty);
            info.send(Ok(())).unwrap();

            car.expect(VR_INIT).await;
            let vr = gates.recv().await.unwrap();
            let mut start = audio.try_submit(MicStart).unwrap();
            car.start_the_encoder().await;
            sink.navi(Navi::Pcm {
                timestamp_ms: 0,
                data: vec![1, 2],
            });
            car.expect(NAVI_TTS_INIT).await;
            car.expect(NAVI_TTS_DATA).await;
            let last = Instant::now();
            car.expect(MODULE_STATUS).await;
            assert_eq!(last.elapsed(), Duration::from_millis(500));
            car.expect(NAVI_TTS_END).await;
            assert_eq!(last.elapsed(), Duration::from_millis(700));
            car.expect(VIDEO_HEARTBEAT).await;
            assert_eq!(init.try_recv().unwrap_err(), TryRecvError::Empty);
            assert_eq!(start.try_recv().unwrap_err(), TryRecvError::Empty);
            vr.send(Ok(())).unwrap();
            init.await.unwrap().unwrap();

            car.expect(MIC_RECOG_START).await;
            let capture = gates.recv().await.unwrap();
            mic_block(&mut car, &[1, 2]).await;
            assert!(mic.heard.lock().unwrap().is_empty());
            capture.send(Ok(())).unwrap();
            start.await.unwrap().unwrap();
            mic_block(&mut car, &[3, 4]).await;
            assert_eq!(mic.next_block().await, [3, 4]);
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn snapshot_follows_the_queued_module_status_while_its_receipt_waits() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::default()
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, audio, _| async move {
                car.greet(1).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                let mut running = audio.try_submit(SetVrModule(VrStatus::Running)).unwrap();
                let body = proto::module_status(proto::VR_MODULE, proto::VR_RUNNING);
                assert_eq!(car.expect(VR_MODULE_STATUS).await.body, body);
                let vr = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(400)).await;
                // Make the completion available at the snapshot deadline.
                vr.send(Ok(())).unwrap();
                tokio::time::advance(Duration::from_millis(100)).await;
                assert_eq!(car.expect(MODULE_STATUS).await.body, body);
                let cmd = gates.recv().await.unwrap();
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 1), (6, 0)])
                );
                assert_eq!(running.try_recv().unwrap_err(), TryRecvError::Empty);
                cmd.send(Ok(())).unwrap();
                running.await.unwrap().unwrap();
            },
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn failure_of_md_info_or_either_module_frame_retires_the_queue() {
    for failed in [MD_INFO, VR_MODULE_STATUS, MODULE_STATUS] {
        let host = Host {
            pre_submit: failed == MD_INFO,
            ..Host::default()
        };
        let (tx, mut gates) = mpsc::channel(1);
        let result = host
            .connect_with(
                65536,
                |pipe| Gated(pipe, tx),
                |mut car, audio, _| async move {
                    car.greet(1).await;
                    let running = audio.try_submit(SetVrModule(VrStatus::Running)).unwrap();
                    let queued = audio.try_submit(VrStop).unwrap();
                    let mut gate = gates.recv().await.unwrap();
                    if failed != MD_INFO {
                        gate.send(Ok(())).unwrap();
                        car.expect(VR_MODULE_STATUS).await;
                        gate = gates.recv().await.unwrap();
                        if failed == MODULE_STATUS {
                            gate.send(Ok(())).unwrap();
                            car.expect(MODULE_STATUS).await;
                            gate = gates.recv().await.unwrap();
                        }
                    }
                    gate.send(Err(io::Error::new(ErrorKind::BrokenPipe, "socket failed")))
                        .unwrap();
                    if failed == MD_INFO {
                        assert!(running.await.is_err());
                    } else {
                        let error = running.await.unwrap().unwrap_err();
                        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
                        assert!(error.to_string().contains(&format!("{failed:#010x}")));
                    }
                    assert!(queued.await.is_err());
                    audio.closed().await;
                    assert!(frame::read_chunk(&mut car.pipe).await.unwrap().is_none());
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err().root_cause().to_string(),
            "socket failed"
        );
        if failed == MD_INFO {
            let init = host.init.lock().unwrap().take().unwrap();
            assert!(init.await.is_err());
        }
    }
}

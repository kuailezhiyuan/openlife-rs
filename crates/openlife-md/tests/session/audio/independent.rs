use super::*;
use std::io;
use tokio::sync::{mpsc, oneshot};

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
        let (gate, done) = oneshot::channel();
        self.send(chunk).await?;
        self.1.try_send(gate).unwrap();
        done.await.unwrap()
    }
}

async fn gated_info(car: &mut Car, gates: &mut mpsc::Receiver<Gate>) -> Gate {
    car.version(1).await;
    car.request_info().await;
    gates.recv().await.unwrap()
}

async fn confirm_info(car: &mut Car, gate: Gate) {
    gate.send(Ok(())).unwrap();
    assert!(car.expect(SCREEN_ON).await.body.is_empty());
    car.expect_configuration(1).await;
}

#[tokio::test(start_paused = true)]
async fn hu_info_without_a_version_or_retained_handle_needs_no_confirmed_write() {
    let mobile = super::super::handshake::Mobile::default();
    let ports = ports(
        quiet(),
        &mobile,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let machine = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, gates) = mpsc::channel(1);
    let peer = async {
        let mut car = Car { pipe };
        car.request_info().await;
        assert!(gates.is_empty());
        car.expect(SCREEN_ON).await;
        car.expect(FEATURE_CONFIG_REQUEST).await;
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::modules_at_rest()
        );
        assert!(ports.report.session_up());
    };
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &machine, None, &ports),
        peer
    );
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn init_from_connected_waits_for_md_info_and_capture_follows_playback_in_fifo_order() {
    let host = Host {
        pre_submit: true,
        ..Host::default()
    };
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, mic| async move {
            car.expect_silence(Duration::from_millis(100)).await;
            let info = gated_info(&mut car, &mut gates).await;
            car.expect_silence(Duration::from_millis(50)).await;
            confirm_info(&mut car, info).await;
            assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(16000, 1));
            let vr = gates.recv().await.unwrap();
            session.try_send(Audio(MicStart)).unwrap();
            car.expect_silence(Duration::from_millis(50)).await;
            vr.send(Ok(())).unwrap();
            car.expect(MIC_RECOG_START).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            mic_block(&mut car, &[3, 4]).await;
            assert_eq!(mic.next_block().await, [3, 4]);
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn both_vr_module_writes_finish_in_order_before_the_next_command() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::default()
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                session
                    .try_send(Audio(SetVrModule(VrStatus::Running)))
                    .unwrap();
                session.try_send(Audio(VrStop)).unwrap();
                let body = proto::module_status(proto::VR_MODULE, proto::VR_RUNNING);
                assert_eq!(car.expect(VR_MODULE_STATUS).await.body, body);
                let vr = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(400)).await;
                vr.send(Ok(())).unwrap();
                assert_eq!(car.expect(MODULE_STATUS).await.body, body);
                let cmd = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(150)).await;
                cmd.send(Ok(())).unwrap();
                car.expect(VR_STOP).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            },
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn navigation_module_write_must_complete_before_a_queued_audio_command() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::default()
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                session
                    .try_send(HostCommand::Navigation(HostNavigation::RouteStarted(
                        RouteId(1),
                    )))
                    .unwrap();
                session.try_send(Audio(MicStart)).unwrap();
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
                );
                let module = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(50)).await;
                module.send(Ok(())).unwrap();
                car.expect(MIC_RECOG_START).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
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
                |mut car, session, _| async move {
                    let mut gate = gated_info(&mut car, &mut gates).await;
                    session
                        .try_send(Audio(SetVrModule(VrStatus::Running)))
                        .unwrap();
                    session.try_send(Audio(VrStop)).unwrap();
                    if failed != MD_INFO {
                        confirm_info(&mut car, gate).await;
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
                    session.closed().await;
                    assert!(frame::read_chunk(&mut car.pipe).await.unwrap().is_none());
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err().root_cause().to_string(),
            "socket failed"
        );
    }
}

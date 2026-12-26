use super::super::transport::{confirm_info, gated_info, Gate, Gated};
use super::*;
use crate::{CallCommand, Chunk, NativeError, NativeSession};
use tokio::io::AsyncWriteExt;

fn raw(service: u32, time: u32, data: &[u8]) -> Chunk {
    let channel = service >> 16;
    Chunk {
        channel,
        body: frame::encode(channel, service, time, data),
    }
}

fn reset_frames() -> [(u32, Vec<u8>); 6] {
    [
        (MIC_RECORD_END, vec![]),
        (VR_STOP, vec![]),
        (NAVI_TTS_END, vec![]),
        (MEDIA_STOP, vec![]),
        (
            VR_MODULE_STATUS,
            proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE),
        ),
        (MODULE_STATUS, proto::modules_at_rest()),
    ]
}

async fn expect_reset(car: &mut Car) {
    for (service, body) in reset_frames() {
        assert_eq!(car.expect(service).await.body, body);
    }
}

async fn ready(car: &mut Car) {
    car.greet(1).await;
    car.expect(MODULE_STATUS).await;
}

async fn claim(handle: &SessionHandle, car: &mut Car) -> NativeSession {
    let native = handle.acquire_native().await.unwrap();
    // StandardBehavior closes the old route on SourceChanged.
    assert_eq!(
        car.expect(MODULE_STATUS).await.body,
        proto::module_status(proto::NAVI_MODULE, proto::NAVI_IDLE)
    );
    native
}

async fn gated_claim(
    handle: &SessionHandle,
    car: &mut Car,
    gates: &mut mpsc::Receiver<Gate>,
) -> NativeSession {
    let (native, ()) = tokio::join!(claim(handle, car), async {
        gates.recv().await.unwrap().send(Ok(())).unwrap();
    });
    native
}

#[tokio::test(start_paused = true)]
async fn round_trip_preserves_frames_and_keeps_the_car_session() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, handle, mic| async move {
        assert_eq!(
            handle.acquire_native().await.unwrap_err(),
            NativeError::NotReady
        );
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        let mut native = claim(&handle, &mut car).await;
        assert_eq!(
            handle.clone().acquire_native().await.unwrap_err(),
            NativeError::Busy
        );
        assert!(handle.try_send(HostCommand::Microphone(true)).is_err());
        let (rx, tx) = native.io();
        for service in [MD_INFO, VIDEO_HEARTBEAT, HU_MODULE_CONTROL, VR_MIC_DATA] {
            assert_eq!(
                tx.send(raw(service, 0, &[])).await.unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
        let mut broken = raw(MEDIA_DATA, 0, &[1]);
        broken.body.pop();
        assert_eq!(
            tx.send(broken).await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        sink.media(Media::Ended);
        sink.navi(Navi::Pcm {
            timestamp_ms: 10,
            data: vec![9, 9],
        });
        let format = proto::media_init(44100, 2);
        for (service, data) in [
            (MEDIA_INIT, format.as_slice()),
            (MEDIA_STOP, &[]),
            (MEDIA_INIT, &format),
            (MEDIA_DATA, &[5, 6]),
        ] {
            tx.send_confirmed(raw(service, 0xfedcba98, data))
                .await
                .unwrap();
            let message = car.expect(service).await;
            assert_eq!(message.timestamp_ms, Some(0xfedcba98));
            assert_eq!(message.body, data);
        }
        mic_block(&mut car, &[1, 2]).await;
        tx.send_confirmed(raw(MIC_RECOG_START, 0, &[]))
            .await
            .unwrap();
        car.expect(MIC_RECOG_START).await;
        for service in [
            VR_MIC_DATA,
            VR_AUDIO_DONE,
            NAVI_TTS_DONE,
            HU_MODULE_CONTROL,
            HU_PAUSE_MEDIA,
            HU_MIC_RECORD_PREPARE_DONE,
            HU_MIC_SOUND_EFFECT_DONE,
        ] {
            let chunk = raw(service, 1234, &[7, 8]);
            frame::write_chunk(&mut car.pipe, chunk.channel, &chunk.body)
                .await
                .unwrap();
            let got = rx.recv().await.unwrap().unwrap();
            assert_eq!((got.channel, got.body), (chunk.channel, chunk.body));
        }
        assert!(mic.heard.lock().unwrap().is_empty());
        tx.send_confirmed(raw(FEATURE_CONFIG_REQUEST, 0, &[]))
            .await
            .unwrap();
        car.expect(FEATURE_CONFIG_REQUEST).await;
        let features = proto::feature_configs(&[("bt", 1)]);
        car.send(HU_FEATURE_CONFIG_RESPONSE, &features).await;
        assert_eq!(
            rx.recv().await.unwrap().unwrap().body,
            raw(HU_FEATURE_CONFIG_RESPONSE, 0, &features).body
        );
        sink.video(vec![0, 0, 1, 0x65], true);
        car.expect(VIDEO_DATA).await;
        car.expect(VIDEO_HEARTBEAT).await;
        tx.send_confirmed(raw(MEDIA_STOP, 0, &[])).await.unwrap();
        car.expect(MEDIA_STOP).await;
        native.release().await.unwrap();
        expect_reset(&mut car).await;
        let native = claim(&handle, &mut car).await;
        native.release().await.unwrap();
        expect_reset(&mut car).await;
        sink.media(Media::Format {
            rate: 44100,
            channels: 2,
        });
        car.expect(MEDIA_INIT).await;
        assert!(handle.closed().now_or_never().is_none());
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_partial_hu_frame_survives_acquisition_and_drop_resets_even_stopped_players() {
    Host::default()
        .connect(65536, |mut car, handle, _| async move {
            ready(&mut car).await;
            let ack = raw(NAVI_TTS_DONE, 87, &[1, 2]);
            let header = frame::outer_head(ack.channel, ack.body.len());
            car.pipe.write_all(&header[..5]).await.unwrap();
            tokio::task::yield_now().await;
            let mut native = claim(&handle, &mut car).await;
            car.pipe.write_all(&header[5..]).await.unwrap();
            car.pipe.write_all(&ack.body).await.unwrap();
            let (rx, tx) = native.io();
            assert_eq!(rx.recv().await.unwrap().unwrap().body, ack.body);
            let mixed = proto::module_statuses(&[(1, 0), (2, 1), (3, 1), (4, 0), (8, 1)]);
            tx.send_confirmed(raw(MODULE_STATUS, 0, &mixed))
                .await
                .unwrap();
            assert_eq!(car.expect(MODULE_STATUS).await.body, mixed);
            for service in [NAVI_TTS_INIT, VR_INIT, VR_STOP] {
                tx.send_confirmed(raw(service, 45, &[])).await.unwrap();
                car.expect(service).await;
            }
            drop(native);
            expect_reset(&mut car).await;
            handle.send(HostCommand::Microphone(true)).await.unwrap();
            car.expect(MODULE_STATUS).await;
            car.expect(MIC_RECOG_START).await;
            let native = claim(&handle, &mut car).await;
            car.expect(MIC_RECORD_END).await;
            car.expect(MODULE_STATUS).await;
            native.release().await.unwrap();
            expect_reset(&mut car).await;
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn release_bypasses_full_fifo_but_waits_for_local_completion() {
    let (gate_tx, mut gates) = mpsc::channel(2);
    Host::default()
        .connect_with(
            65536,
            |pipe| Gated(pipe, gate_tx),
            |mut car, handle, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                let mut cancelled = Box::pin(handle.acquire_native());
                assert!(cancelled.as_mut().now_or_never().is_none());
                car.expect(MODULE_STATUS).await;
                drop(cancelled);
                assert_eq!(
                    handle.acquire_native().await.unwrap_err(),
                    NativeError::Busy
                );
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                tokio::task::yield_now().await;
                let mut native = gated_claim(&handle, &mut car, &mut gates).await;
                let (rx, tx) = native.io();
                let mut written = tx
                    .start_confirmed(raw(MIC_RECOG_START, 0, &[]))
                    .await
                    .unwrap()
                    .into_pending()
                    .unwrap();
                car.expect(MIC_RECOG_START).await;
                let gate = gates.recv().await.unwrap();
                assert!(written.as_mut().now_or_never().is_none());
                mic_block(&mut car, &[1, 2]).await;
                car.send(HU_MIC_RECORD_PREPARE_DONE, &[]).await;
                assert_eq!(rx.recv().await.unwrap().unwrap().channel, frame::CMD);
                for _ in 0..8 {
                    tx.send(raw(VR_DATA, 0, &[1])).await.unwrap();
                }
                assert!(tx.send(raw(VR_DATA, 0, &[2])).now_or_never().is_none());
                let mut release = Box::pin(native.release());
                assert!(release.as_mut().now_or_never().is_none());
                gate.send(Ok(())).unwrap();
                written.await.unwrap();
                for (service, body) in reset_frames() {
                    assert_eq!(car.expect(service).await.body, body);
                    let gate = gates.recv().await.unwrap();
                    // Independent command replies still pass while each reset write waits.
                    car.send(HU_GO_TO_FOREGROUND, &[]).await;
                    car.expect(GO_TO_FOREGROUND_RESPONSE).await;
                    assert_eq!(
                        handle.acquire_native().await.unwrap_err(),
                        NativeError::Busy
                    );
                    assert!(release.as_mut().now_or_never().is_none());
                    gate.send(Ok(())).unwrap();
                }
                release.await.unwrap();
                car.expect_silence(Duration::from_millis(50)).await;
            },
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn call_is_not_preempted_and_inbound_overload_ends_only_the_round() {
    Host::default()
        .connect(65536, |mut car, handle, _| async move {
            ready(&mut car).await;
            handle
                .send(HostCommand::Call(CallCommand::Start {
                    muted: true,
                    microphone: false,
                }))
                .await
                .unwrap();
            car.expect_silence(Duration::from_millis(5)).await;
            let mut acquire = Box::pin(handle.acquire_native());
            assert!(acquire.as_mut().now_or_never().is_none());
            handle
                .try_send(HostCommand::Call(CallCommand::End))
                .unwrap();
            assert_eq!(acquire.await.unwrap_err(), NativeError::Busy);
            car.expect_silence(Duration::from_millis(5)).await;
            let native = claim(&handle, &mut car).await;
            for _ in 0..17 {
                car.send(HU_PAUSE_MEDIA, &[]).await;
            }
            // Overflow alone must reset the car, even with the owner still alive.
            expect_reset(&mut car).await;
            assert_eq!(native.release().await.unwrap_err(), NativeError::Overflow);
            claim(&handle, &mut car).await.release().await.unwrap();
            expect_reset(&mut car).await;
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn mic_end_discards_queued_and_in_flight_audio_before_confirmation() {
    let (gate_tx, mut gates) = mpsc::channel(2);
    Host::default()
        .connect_with(
            65536,
            |pipe| Gated(pipe, gate_tx),
            |mut car, handle, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                let mut native = gated_claim(&handle, &mut car, &mut gates).await;
                let (rx, tx) = native.io();
                let start = tx
                    .start_confirmed(raw(MIC_RECOG_START, 0, &[]))
                    .await
                    .unwrap();
                car.expect(MIC_RECOG_START).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                start.wait().await.unwrap();

                // Queue a sample before END and check it before the writer runs again.
                mic_block(&mut car, &[3, 4]).await;
                let mut end = tx
                    .start_confirmed(raw(MIC_RECORD_END, 0, &[]))
                    .await
                    .unwrap()
                    .into_pending()
                    .unwrap();
                assert!(rx.recv().now_or_never().is_none());
                car.expect(MIC_RECORD_END).await;
                let gate = gates.recv().await.unwrap();
                mic_block(&mut car, &[7, 8]).await;
                car.send(HU_PAUSE_MEDIA, &[]).await;
                assert_eq!(
                    rx.recv().await.unwrap().unwrap().body,
                    raw(HU_PAUSE_MEDIA, 0, &[]).body
                );
                assert!(end.as_mut().now_or_never().is_none());
                gate.send(Ok(())).unwrap();
                end.await.unwrap();
                mic_block(&mut car, &[9, 10]).await;
                assert!(rx.recv().now_or_never().is_none());
            },
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn native_recorders_share_one_connection_and_drop_samples_before_restart() {
    Host::default()
        .connect(65536, |mut car, handle, _| async move {
            ready(&mut car).await;
            let mut first = claim(&handle, &mut car).await;
            first
                .io()
                .1
                .send_confirmed(raw(MIC_RECOG_START, 0, &[]))
                .await
                .unwrap();
            car.expect(MIC_RECOG_START).await;
            let old = raw(VR_MIC_DATA, 52, &[4, 6]);
            car.pipe
                .write_all(&frame::outer_head(old.channel, old.body.len()))
                .await
                .unwrap();
            car.pipe.write_all(&old.body[..4]).await.unwrap();
            tokio::task::yield_now().await;
            first.release().await.unwrap();
            expect_reset(&mut car).await;
            let mut second = claim(&handle, &mut car).await;
            let (rx, tx) = second.io();
            // Finish the old frame before the new owner requests capture.
            car.pipe.write_all(&old.body[4..]).await.unwrap();
            car.send(HU_PAUSE_MEDIA, &[]).await;
            assert_eq!(rx.recv().await.unwrap().unwrap().channel, frame::CMD);

            tx.send_confirmed(raw(MIC_RECOG_START, 0, &[]))
                .await
                .unwrap();
            car.expect(MIC_RECOG_START).await;
            mic_block(&mut car, &[7, 8]).await;
            assert_eq!(
                rx.recv().await.unwrap().unwrap().body,
                raw(VR_MIC_DATA, 0, &[7, 8]).body
            );
            second.release().await.unwrap();
            expect_reset(&mut car).await;
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn managed_and_native_capture_can_resume_after_each_other() {
    Host::default()
        .connect(65536, |mut car, handle, mic| async move {
            ready(&mut car).await;
            handle.send(HostCommand::Microphone(true)).await.unwrap();
            car.expect(MODULE_STATUS).await;
            car.expect(MIC_RECOG_START).await;
            let mut native = claim(&handle, &mut car).await;
            car.expect(MIC_RECORD_END).await;
            car.expect(MODULE_STATUS).await;
            let (rx, tx) = native.io();
            tx.send_confirmed(raw(MIC_RECORD_WAKEUP_START, 0, &[]))
                .await
                .unwrap();
            car.expect(MIC_RECORD_WAKEUP_START).await;
            mic_block(&mut car, &[1, 2]).await;
            assert_eq!(
                rx.recv().await.unwrap().unwrap().body,
                raw(VR_MIC_DATA, 0, &[1, 2]).body
            );
            native.release().await.unwrap();
            expect_reset(&mut car).await;
            handle.send(HostCommand::Microphone(true)).await.unwrap();
            car.expect(MODULE_STATUS).await;
            car.expect(MIC_RECOG_START).await;
            mic_block(&mut car, &[3, 4]).await;
            assert_eq!(mic.next_block().await, [3, 4]);
            assert!(handle.closed().now_or_never().is_none());
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn ended_music_only_needs_module_idle_on_takeover() {
    let host = Host::default();
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, handle, _| async move {
        ready(&mut car).await;
        sink.media(Media::Format {
            rate: 44100,
            channels: 2,
        });
        sink.media(Media::Ended);
        for service in [
            MEDIA_INIT,
            MEDIA_STOP,
            MEDIA_INIT,
            MODULE_STATUS,
            MODULE_STATUS,
            MEDIA_STOP,
        ] {
            car.expect(service).await;
        }
        let native = claim(&handle, &mut car).await;
        assert_eq!(
            car.expect(MODULE_STATUS).await.body,
            proto::module_status(proto::MUSIC_MODULE, proto::MUSIC_IDLE)
        );
        native.release().await.unwrap();
        expect_reset(&mut car).await;
        car.expect_silence(Duration::from_millis(50)).await;
    })
    .await
    .unwrap();
}

fn assert_timeout(result: Result<()>) {
    let err = result.unwrap_err();
    let timed_out = err.chain().any(|cause| {
        cause.is::<tokio::time::error::Elapsed>()
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
    });
    assert!(timed_out, "{err:#}");
}

#[tokio::test(start_paused = true)]
async fn blocked_serial_cleanup_times_out_instead_of_granting() {
    let result = Host::default()
        .connect(frame::OUTER_HEAD, |mut car, handle, _| async move {
            ready(&mut car).await;
            handle.send(HostCommand::Microphone(true)).await.unwrap();
            car.expect(MODULE_STATUS).await;
            car.expect(MIC_RECOG_START).await;
            let mut acquire = Box::pin(handle.acquire_native());
            assert!(acquire.as_mut().now_or_never().is_none());
            car.expect(MODULE_STATUS).await;
            // Leave MIC_RECORD_END blocked after its USB envelope.
            assert_eq!(acquire.await.unwrap_err(), NativeError::Closed);
            handle.closed().await;
        })
        .await;
    assert_timeout(result);
}

#[tokio::test(start_paused = true)]
async fn blocked_car_reply_does_not_pin_native_release() {
    let result = Host::default()
        .connect(frame::OUTER_HEAD, |mut car, handle, _| async move {
            ready(&mut car).await;
            let (native, _) = tokio::join!(handle.acquire_native(), car.expect(MODULE_STATUS));
            let native = native.unwrap();
            car.send(HU_GO_TO_FOREGROUND, &[]).await;
            let mut envelope = [0; frame::OUTER_HEAD];
            car.pipe.read_exact(&mut envelope).await.unwrap();
            // The reply itself fits in the pipe, so block the next one.
            car.send(HU_GO_TO_FOREGROUND, &[]).await;
            tokio::task::yield_now().await;
            assert_eq!(
                native.release().await.unwrap_err(),
                NativeError::RecoveryFailed
            );
            handle.closed().await;
        })
        .await;
    assert_timeout(result);
}

async fn blocked_video_write(data: &[u8]) {
    let host = Host::default();
    let (device, pipe) = tokio::io::duplex(frame::OUTER_HEAD);
    let settings = Machine::default();
    let ports = ports(
        host.outlet.clone(),
        &host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let peer = async {
        let mut car = Car { pipe };
        let handle = host.control();
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        let (native, _) = tokio::join!(handle.acquire_native(), car.expect(MODULE_STATUS));
        let native = native.unwrap();
        if !data.is_empty() {
            host.outlet.sink().video(data.to_vec(), true);
        }
        // Even the empty heartbeat has a 12-byte inner header, too big for the pipe.
        let mut envelope = [0; frame::OUTER_HEAD];
        car.pipe.read_exact(&mut envelope).await.unwrap();
        assert_eq!(
            envelope,
            frame::outer_head(frame::VIDEO, frame::head_len(frame::VIDEO) + data.len())
        );
        assert_eq!(
            native.release().await.unwrap_err(),
            NativeError::RecoveryFailed
        );
        handle.closed().await;
    };
    // The heartbeat interval plus the write limit exceeds Host::connect's budget.
    tokio::time::timeout(Duration::from_secs(8), async {
        let (result, ()) =
            tokio::join!(biased; run_transport(Multiplexed(device), &settings, None, &ports), peer);
        assert_timeout(result);
    })
    .await
    .expect("blocked video write must disconnect and finish release");
}

#[tokio::test(start_paused = true)]
async fn blocked_serial_heartbeat_fails_native_release() {
    blocked_video_write(&[]).await;
}

#[tokio::test(start_paused = true)]
async fn blocked_serial_video_frame_fails_native_release() {
    blocked_video_write(&[0, 0, 1, 0x65]).await;
}

#[tokio::test(start_paused = true)]
async fn cancelled_end_keeps_capture_but_overflow_revokes_it_before_reset() {
    let (gate_tx, mut gates) = mpsc::channel(2);
    Host::default()
        .connect_with(
            65536,
            |pipe| Gated(pipe, gate_tx),
            |mut car, handle, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                let mut native = gated_claim(&handle, &mut car, &mut gates).await;
                let (rx, tx) = native.io();
                let start = tx
                    .start_confirmed(raw(MIC_RECOG_START, 0, &[]))
                    .await
                    .unwrap();
                car.expect(MIC_RECOG_START).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                start.wait().await.unwrap();
                tx.send(raw(VR_DATA, 0, &[1, 2])).await.unwrap();
                car.expect(VR_DATA).await;
                let blocked = gates.recv().await.unwrap();
                for _ in 0..8 {
                    tx.send(raw(VR_DATA, 0, &[3, 4])).await.unwrap();
                }
                // No slot for END. Cancelling the send must leave this recording alone.
                assert!(tx
                    .send(raw(MIC_RECORD_END, 0, &[]))
                    .now_or_never()
                    .is_none());
                mic_block(&mut car, &[5, 6]).await;
                assert_eq!(
                    rx.recv().await.unwrap().unwrap().body,
                    raw(VR_MIC_DATA, 0, &[5, 6]).body
                );
                for _ in 0..17 {
                    car.send(VR_MIC_DATA, &[7, 8]).await;
                }
                car.send(HU_GO_TO_FOREGROUND, &[]).await;
                car.expect(GO_TO_FOREGROUND_RESPONSE).await;
                assert!(rx.recv().await.unwrap().is_none());
                blocked.send(Ok(())).unwrap();
                for (service, _) in reset_frames() {
                    car.expect(service).await;
                    gates.recv().await.unwrap().send(Ok(())).unwrap();
                }
                assert_eq!(native.release().await.unwrap_err(), NativeError::Overflow);
            },
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn hfp_call_blocks_native_until_phone_inactive() {
    Host::default()
        .connect(65536, |mut car, handle, _| async move {
            ready(&mut car).await;
            handle.send(HostCommand::PhoneActive(true)).await.unwrap();
            car.expect_silence(Duration::from_millis(10)).await;
            assert_eq!(
                handle.acquire_native().await.unwrap_err(),
                NativeError::Busy
            );

            handle.send(HostCommand::PhoneActive(false)).await.unwrap();
            car.expect_silence(Duration::from_millis(2050)).await;
            let _native = claim(&handle, &mut car).await;
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_native_session_survives_past_write_limit() {
    Host::default()
        .connect(65536, |mut car, handle, _| async move {
            ready(&mut car).await;
            let native = claim(&handle, &mut car).await;
            tokio::time::sleep(Duration::from_millis(5200)).await;
            native.release().await.unwrap();
            for service in [
                MIC_RECORD_END,
                VR_STOP,
                NAVI_TTS_END,
                MEDIA_STOP,
                VR_MODULE_STATUS,
                MODULE_STATUS,
            ] {
                car.expect(service).await;
            }
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn managed_blocked_serial_write_times_out() {
    let host = Watched::default();
    let ports = ports(
        Arc::new(Outlet::new()),
        &host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(64);
    let settings = Machine::default();
    let peer = async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        // Stop reading so the tiny duplex buffer fills on managed audio writes.
        sink.navi(Navi::Format {
            rate: 16_000,
            channels: 1,
        });
        for i in 0..8 {
            sink.navi(Navi::Pcm {
                timestamp_ms: i,
                data: vec![i as u8; 64],
            });
        }
        // Keep the pipe open without reading until the session times out.
        let _keep = car;
        std::future::pending::<()>().await;
    };
    let result = tokio::time::timeout(Duration::from_secs(7), async {
        tokio::select! {
            biased;
            res = run_transport(Multiplexed(device), &settings, None, &ports) => res,
            () = peer => unreachable!(),
        }
    })
    .await
    .expect("managed blocked serial write must time out");
    assert_timeout(result);
}

#[tokio::test(start_paused = true)]
async fn concurrent_acquire_returns_busy_immediately_during_preparing() {
    let host = Host::default();
    let (tx, mut gates) = mpsc::channel(2);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, handle, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            handle.send(HostCommand::Microphone(true)).await.unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MIC_RECOG_START).await;
            let mic_start = gates.recv().await.unwrap();

            // Finish MIC_START so prepare_native accepts the first request,
            // then stall MIC_END so the first request stays in Phase::Preparing.
            mic_start.send(Ok(())).unwrap();
            tokio::task::yield_now().await;
            let first = handle.acquire_native();
            tokio::pin!(first);
            assert!(first.as_mut().now_or_never().is_none());
            // SourceChanged emits NAVI=0 on writes.module and release emits
            // MIC_RECORD_END on writes.audio simultaneously; stall both.
            car.expect(MODULE_STATUS).await;
            let navi_idle = gates.recv().await.unwrap();
            car.expect(MIC_RECORD_END).await;
            let mic_end = gates.recv().await.unwrap();
            // Bypass `try_read()` to verify the session loop itself rejects
            // queued requests with Busy while `Phase::Preparing` is active.
            let (grant_tx, grant_rx) = tokio::sync::oneshot::channel();
            handle.acquire.try_send(grant_tx).unwrap();
            let err = tokio::time::timeout(Duration::from_millis(50), grant_rx)
                .await
                .expect("second acquire must not block while preparing")
                .unwrap()
                .unwrap_err();
            assert_eq!(err, NativeError::Busy);
            navi_idle.send(Ok(())).unwrap();
            mic_end.send(Ok(())).unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            let native = first.await.unwrap();
            drop(native);
            for service in [
                MIC_RECORD_END,
                VR_STOP,
                NAVI_TTS_END,
                MEDIA_STOP,
                VR_MODULE_STATUS,
                MODULE_STATUS,
            ] {
                car.expect(service).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            }
        },
    )
    .await
    .unwrap();
}

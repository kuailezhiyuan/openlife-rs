use super::super::transport::{confirm_info, gated_info, Gated};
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
        car.expect(MIC_RECORD_END).await;
        let native = claim(&handle, &mut car).await;
        native.release().await.unwrap();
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
async fn a_partial_hu_frame_survives_acquisition_and_drop_cleans_only_active_players() {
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
            car.expect(NAVI_TTS_END).await;
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_statuses(&[(2, 0), (3, 0)])
            );
            handle.send(HostCommand::Microphone(true)).await.unwrap();
            car.expect(MODULE_STATUS).await;
            car.expect(MIC_RECOG_START).await;
            let native = claim(&handle, &mut car).await;
            car.expect(MIC_RECORD_END).await;
            car.expect(MODULE_STATUS).await;
            native.release().await.unwrap();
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
                let (native, ()) = tokio::join!(handle.acquire_native(), async {
                    car.expect(MODULE_STATUS).await;
                    gates.recv().await.unwrap().send(Ok(())).unwrap();
                });
                let mut native = native.unwrap();
                let (rx, tx) = native.io();
                let mut written = tx
                    .start_confirmed(raw(MIC_RECOG_START, 0, &[]))
                    .await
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
                car.expect(MIC_RECORD_END).await;
                assert_eq!(
                    handle.acquire_native().await.unwrap_err(),
                    NativeError::Busy
                );
                assert!(release.as_mut().now_or_never().is_none());
                // A stalled cleanup must not block independent command replies.
                car.send(HU_GO_TO_FOREGROUND, &[]).await;
                car.expect(GO_TO_FOREGROUND_RESPONSE).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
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
            mic_block(&mut car, &[]).await;
            assert_eq!(native.release().await.unwrap_err(), NativeError::Overflow);
            claim(&handle, &mut car).await.release().await.unwrap();
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn old_microphone_fragment_cannot_be_delivered_to_another_owner() {
    let result = Host::default()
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
            car.expect(MIC_RECORD_END).await;
            let mut second = claim(&handle, &mut car).await;
            let (rx, tx) = second.io();
            assert!(tx
                .send_confirmed(raw(MIC_RECOG_START, 0, &[]))
                .await
                .is_err());
            assert!(rx.recv().await.unwrap().is_none());
            handle.closed().await;
        })
        .await
        .unwrap_err();
    assert!(result.to_string().contains("reconnect before recording"));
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
        car.expect_silence(Duration::from_millis(50)).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn blocked_serial_cleanup_times_out_instead_of_granting() {
    let err = Host::default()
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
        .await
        .unwrap_err();
    assert!(err.to_string().contains("drain audio"));
}

#[tokio::test(start_paused = true)]
async fn blocked_car_reply_does_not_pin_native_release() {
    let err = Host::default()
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
        .await
        .unwrap_err();
    assert!(err.to_string().contains("handle car frame"));
}

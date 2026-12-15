use super::super::transport::{confirm_info, gated_info, Gated};
use super::*;
use crate::{CallCommand as C, CallMode::*, HostCommand::Call};

fn start(microphone: bool) -> HostCommand {
    Call(C::Start { microphone })
}

fn pcm() -> HostCommand {
    Call(C::Pcm {
        timestamp_ms: 27,
        data: vec![1, 2, 3, 4],
    })
}

#[tokio::test(start_paused = true)]
async fn media_call_waits_for_music_stop_and_every_cross_channel_write() {
    let host = &Host::with_call_mode(MediaMic);
    let sink = host.outlet.sink();
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            sink.media(Media::Format {
                rate: 48_000,
                channels: 2,
            });
            for service in [
                MEDIA_INIT,
                MEDIA_STOP,
                MEDIA_INIT,
                MODULE_STATUS,
                MODULE_STATUS,
            ] {
                car.expect(service).await;
            }
            for command in [start(true), pcm(), Call(C::End)] {
                session.send(command).await.unwrap();
            }
            let selected = Some(MediaMic);
            for (index, service) in [
                MEDIA_STOP,
                MODULE_STATUS,
                MEDIA_INIT,
                MIC_RECOG_START,
                MEDIA_DATA,
                MIC_RECORD_END,
                MEDIA_STOP,
                MODULE_STATUS,
            ]
            .into_iter()
            .enumerate()
            {
                let message = car.expect(service).await;
                match service {
                    MODULE_STATUS => assert_eq!(
                        message.body,
                        proto::module_status(proto::VR_MODULE, i32::from(index == 1))
                    ),
                    MEDIA_INIT => assert_eq!(message.body, proto::media_init(48_000, 2)),
                    MEDIA_DATA => {
                        assert_eq!(message.timestamp_ms, Some(27));
                        assert_eq!(message.body, [1, 2, 3, 4]);
                        sink.navi(Navi::Pcm {
                            timestamp_ms: 0,
                            data: vec![1, 2],
                        });
                        sink.media(Media::Ended);
                    }
                    _ => assert!(message.body.is_empty()),
                }
                let gate = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(10)).await;
                assert_eq!(*host.calls.lock().unwrap(), [selected]);
                gate.send(Ok(())).unwrap();
            }
            car.expect_silence(Duration::from_millis(10)).await;
            assert_eq!(*host.calls.lock().unwrap(), [selected, None]);
            sink.media(Media::Format {
                rate: 48_000,
                channels: 2,
            });
            for service in [
                MEDIA_INIT,
                MEDIA_STOP,
                MEDIA_INIT,
                MODULE_STATUS,
                MODULE_STATUS,
            ] {
                car.expect(service).await;
            }
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn vr_duplex_keeps_recording_separate_from_playback_and_freezes_selection() {
    let host = &Host::with_call_mode(VrDuplex);
    host.connect(65536, |mut car, session, mic| async move {
        car.introduce("20062100").await;
        session.send(start(true)).await.unwrap();
        car.expect(MIC_RECOG_START).await;
        for id in [VR_MODULE_STATUS, MODULE_STATUS] {
            assert_eq!(
                car.expect(id).await.body,
                proto::module_status(proto::VR_MODULE, 1)
            );
        }
        assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(16_000, 1));
        mic_block(&mut car, &[3, 4]).await;
        assert_eq!(mic.next_block().await, [3, 4]);
        for command in [
            start(true),
            Call(C::Microphone(false)),
            Call(C::Microphone(false)),
            pcm(),
        ] {
            session.send(command).await.unwrap();
        }
        car.expect(MIC_RECORD_END).await;
        assert_eq!(car.expect(VR_DATA).await.body, [1, 2, 3, 4]);
        mic_block(&mut car, &[7, 8]).await;
        assert_eq!(*mic.heard.lock().unwrap(), [3, 4]);
        for command in [Call(C::Microphone(true)), Call(C::End), pcm(), Call(C::End)] {
            session.send(command).await.unwrap();
        }
        car.expect(MIC_RECOG_START).await;
        car.expect(VR_STOP).await;
        car.expect(MIC_RECORD_END).await;
        for id in [VR_MODULE_STATUS, MODULE_STATUS] {
            assert_eq!(
                car.expect(id).await.body,
                proto::module_status(proto::VR_MODULE, 0)
            );
        }
        car.expect_silence(Duration::from_millis(10)).await;
        assert_eq!(*host.calls.lock().unwrap(), [Some(VrDuplex), None]);
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn explicit_call_mode_is_frozen_until_release_then_uses_the_next_profile_mode() {
    let host = &Host::with_call_modes([Muted, TtsMic]);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for command in [
            Call(C::start(Some(MediaMic), true)),
            Call(C::start(Some(VrDuplex), false)),
            pcm(),
            Call(C::End),
            Call(C::start(None, false)),
            pcm(),
            Call(C::End),
        ] {
            session.send(command).await.unwrap();
        }
        for service in [
            MODULE_STATUS,
            MEDIA_INIT,
            MIC_RECOG_START,
            MEDIA_DATA,
            MIC_RECORD_END,
            MEDIA_STOP,
            MODULE_STATUS,
            MODULE_STATUS,
            NAVI_TTS_INIT,
            NAVI_TTS_DATA,
            NAVI_TTS_END,
            MODULE_STATUS,
        ] {
            car.expect(service).await;
        }
        car.expect_silence(Duration::from_millis(10)).await;
        assert_eq!(
            *host.calls.lock().unwrap(),
            [Some(MediaMic), None, Some(TtsMic), None]
        );
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn muted_then_automatic_never_request_capture() {
    let host = &Host::with_call_modes([Muted, DownlinkOnly]);
    host.connect(65536, |mut car, session, mic| async move {
        car.introduce("20062100").await;
        for _ in 0..2 {
            for command in [start(true), Call(C::Microphone(true)), pcm(), Call(C::End)] {
                session.send(command).await.unwrap();
            }
        }
        assert_eq!(
            car.expect(NAVI_TTS_INIT).await.body,
            proto::media_init(16_000, 1)
        );
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [1, 2, 3, 4]);
        car.expect(NAVI_TTS_END).await;
        mic_block(&mut car, &[7, 8]).await;
        assert!(mic.heard.lock().unwrap().is_empty());
        assert_eq!(
            *host.calls.lock().unwrap(),
            [Some(Muted), None, Some(DownlinkOnly), None]
        );
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn call_does_not_inherit_audio_from_the_previous_recorder() {
    let mut host = Host::with_call_mode(MediaMic);
    host.assistant = Some(|cmd| match cmd {
        Listen => vec![MicStart],
        End => vec![MicEnd],
        _ => Vec::new(),
    });
    let host = &host;
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, mic| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            session.send(Assistant(Listen)).await.unwrap();
            car.expect(MIC_RECOG_START).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            mic_block(&mut car, &[1, 2]).await;
            assert_eq!(mic.next_block().await, [1, 2]);
            session.send(start(true)).await.unwrap();
            for service in [MIC_RECORD_END, MODULE_STATUS, MEDIA_INIT, MIC_RECOG_START] {
                car.expect(service).await;
                let gate = gates.recv().await.unwrap();
                mic_block(&mut car, &[3, 4]).await;
                assert_eq!(*mic.heard.lock().unwrap(), [1, 2]);
                gate.send(Ok(())).unwrap();
            }
            mic_block(&mut car, &[5, 6]).await;
            assert_eq!(mic.next_block().await, [1, 2, 5, 6]);
            session.send(Call(C::End)).await.unwrap();
            for service in [MIC_RECORD_END, MEDIA_STOP, MODULE_STATUS] {
                car.expect(service).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            }
            car.expect_silence(Duration::from_millis(10)).await;
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_call_teardown_closes_the_session_without_signalling_release() {
    let host = &Host::default();
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    let result = host
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                session.send(start(false)).await.unwrap();
                session.send(Call(C::End)).await.unwrap();
                car.expect(NAVI_TTS_INIT).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                car.expect(NAVI_TTS_END).await;
                gates
                    .recv()
                    .await
                    .unwrap()
                    .send(Err(std::io::Error::other("call teardown failed")))
                    .unwrap();
                session.closed().await;
            },
        )
        .await;
    assert!(format!("{:#}", result.unwrap_err()).contains("call teardown failed"));
    assert_eq!(*host.calls.lock().unwrap(), [Some(DownlinkOnly)]);
    // A new session on the same outlet inherits no call or capture state.
    host.call_modes.lock().unwrap().push_back(Muted);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        session.send(pcm()).await.unwrap();
        session.send(start(true)).await.unwrap();
        session.send(Call(C::End)).await.unwrap();
        car.expect_silence(Duration::from_millis(10)).await;
        assert_eq!(&host.calls.lock().unwrap()[1..], &[Some(Muted), None]);
    })
    .await
    .unwrap();
}

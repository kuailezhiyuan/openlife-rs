use super::*;
use openlife_md::{
    AssistantCommand,
    CallCommand::*,
    CallMode,
    HostCommand::{Assistant, Call, Navigation, PhoneActive},
};

async fn status(hu: &mut DuplexStream, module: i32, value: i32) {
    assert_eq!(
        expect(hu, MODULE_STATUS).await,
        proto::module_status(module, value)
    );
}

#[tokio::test(start_paused = true)]
async fn bluetooth_hangup_clears_phone_state_without_extra_vr_writes() {
    for channel in ["20772104", "20772105", "20062100"] {
        replay(channel, |mut hu, session, host| async move {
            for active in [true, false, false] {
                session.send(PhoneActive(active)).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            sync_input(&mut hu).await;
            for active in [true, true, false, false] {
                session.send(PhoneActive(active)).await.unwrap();
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            sync_input(&mut hu).await;
            assert!(host.presses.lock().unwrap().is_empty());
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn call_release_stays_clean_across_phone_inactive() {
    replay_call(
        "20772104",
        CallMode::MediaMic,
        |mut hu, session, _| async move {
            session.send(PhoneActive(true)).await.unwrap();
            session
                .send(Call(Start {
                    microphone: false,
                    muted: false,
                }))
                .await
                .unwrap();
            status(&mut hu, proto::VR_MODULE, 1).await;
            expect(&mut hu, MEDIA_INIT).await;
            session.send(PhoneActive(false)).await.unwrap();
            session.send(Call(End)).await.unwrap();
            expect(&mut hu, MEDIA_STOP).await;
            status(&mut hu, proto::VR_MODULE, 0).await;
            sync_input(&mut hu).await;
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_call_and_phone_end_in_either_order_without_extra_vr_writes() {
    for phone_first in [false, true] {
        replay_call(
            "20772104",
            CallMode::MediaMic,
            |mut hu, session, _| async move {
                session.send(PhoneActive(true)).await.unwrap();
                session
                    .send(Call(Start {
                        microphone: true,
                        muted: false,
                    }))
                    .await
                    .unwrap();
                status(&mut hu, proto::VR_MODULE, 1).await;
                expect(&mut hu, MEDIA_INIT).await;
                expect(&mut hu, MIC_RECOG_START).await;
                if phone_first {
                    session.send(PhoneActive(false)).await.unwrap();
                }
                session.send(Call(End)).await.unwrap();
                expect(&mut hu, MIC_RECORD_END).await;
                expect(&mut hu, MEDIA_STOP).await;
                status(&mut hu, proto::VR_MODULE, 0).await;
                if !phone_first {
                    sync_input(&mut hu).await;
                    session.send(PhoneActive(false)).await.unwrap();
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
                sync_input(&mut hu).await;
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn honda_hangup_leaves_an_independent_recorder_alone() {
    replay("20772104", |mut hu, session, _| async move {
        session.send(HostCommand::Microphone(true)).await.unwrap();
        status(&mut hu, proto::VR_MODULE, 1).await;
        expect(&mut hu, MIC_RECOG_START).await;
        session.send(PhoneActive(true)).await.unwrap();
        session.send(PhoneActive(false)).await.unwrap();
        session.send(HostCommand::Microphone(false)).await.unwrap();
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, proto::VR_MODULE, 0).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        sync_input(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn tts_call_keeps_ch4_open_across_silence_and_only_releases_its_own_navi() {
    for route in [false, true] {
        replay_call(
            "20772104",
            CallMode::TtsMic,
            |mut hu, session, host| async move {
                if route {
                    session
                        .send(Navigation(HostNavigation::RouteStarted(RouteId(2))))
                        .await
                        .unwrap();
                    status(&mut hu, proto::NAVI_MODULE, 1).await;
                }
                session
                    .send(Call(Start {
                        muted: false,
                        microphone: true,
                    }))
                    .await
                    .unwrap();
                status(&mut hu, proto::VR_MODULE, 1).await;
                expect(&mut hu, MIC_RECOG_START).await;
                if !route {
                    status(&mut hu, proto::NAVI_MODULE, 1).await;
                }
                assert_eq!(
                    expect(&mut hu, NAVI_TTS_INIT).await,
                    proto::media_init(16_000, 1)
                );
                send(&mut hu, VR_MIC_DATA, &[3, 4]).await;
                sync_input(&mut hu).await;
                assert_eq!(*host.mic.lock().unwrap(), [3, 4]);

                for timestamp_ms in [0, 900] {
                    session
                        .send(Call(Pcm {
                            timestamp_ms,
                            data: vec![1, 2],
                        }))
                        .await
                        .unwrap();
                    assert_eq!(expect(&mut hu, NAVI_TTS_DATA).await, [1, 2]);
                    if timestamp_ms == 0 {
                        tokio::time::sleep(Duration::from_millis(900)).await;
                    }
                }
                session.send(Call(End)).await.unwrap();
                expect(&mut hu, NAVI_TTS_END).await;
                if !route {
                    status(&mut hu, proto::NAVI_MODULE, 0).await;
                }
                expect(&mut hu, MIC_RECORD_END).await;
                status(&mut hu, proto::VR_MODULE, 0).await;
                if route {
                    session
                        .send(Navigation(HostNavigation::RouteEnded(RouteId(2))))
                        .await
                        .unwrap();
                    status(&mut hu, proto::NAVI_MODULE, proto::NAVI_IDLE).await;
                }
                sync_input(&mut hu).await;
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn media_call_retires_ch4_siri_then_waits_for_real_capture_demand() {
    replay_call(
        "20772104",
        CallMode::MediaMic,
        |mut hu, session, host| async move {
            host.audio.lock().unwrap().assistant = Some(openlife_md::AssistantMode::TtsHalfDuplex);
            session
                .send(Assistant(AssistantCommand::Start { microphone: false }))
                .await
                .unwrap();
            session
                .send(Assistant(AssistantCommand::Reply))
                .await
                .unwrap();
            session
                .send(Assistant(AssistantCommand::Data {
                    timestamp_ms: 0,
                    data: vec![1, 2],
                }))
                .await
                .unwrap();
            status(&mut hu, proto::NAVI_MODULE, 1).await;
            expect(&mut hu, NAVI_TTS_INIT).await;
            expect(&mut hu, NAVI_TTS_DATA).await;
            session
                .send(Call(Start {
                    muted: false,
                    microphone: false,
                }))
                .await
                .unwrap();
            expect(&mut hu, NAVI_TTS_END).await;
            status(&mut hu, proto::NAVI_MODULE, 0).await;
            status(&mut hu, proto::VR_MODULE, 1).await;
            assert_eq!(
                expect(&mut hu, MEDIA_INIT).await,
                proto::media_init(48_000, 2)
            );
            session
                .send(Assistant(AssistantCommand::Start { microphone: true }))
                .await
                .unwrap();
            session
                .send(Call(Pcm {
                    timestamp_ms: 0,
                    data: vec![1, 2, 3, 4],
                }))
                .await
                .unwrap();
            expect(&mut hu, MEDIA_DATA).await;
            session.send(Call(Microphone(true))).await.unwrap();
            expect(&mut hu, MIC_RECOG_START).await;
            session.send(Call(End)).await.unwrap();
            expect(&mut hu, MIC_RECORD_END).await;
            expect(&mut hu, MEDIA_STOP).await;
            status(&mut hu, proto::VR_MODULE, 0).await;
            session
                .send(Assistant(AssistantCommand::Start { microphone: true }))
                .await
                .unwrap();
            expect(&mut hu, MIC_RECOG_START).await;
            status(&mut hu, proto::VR_MODULE, 1).await;
            session
                .send(Assistant(AssistantCommand::End))
                .await
                .unwrap();
            expect(&mut hu, MIC_RECORD_END).await;
            status(&mut hu, proto::VR_MODULE, 0).await;
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_late_mismatching_channel_id_requests_reconnect() {
    for (first, next) in [("20772104", "20062100"), ("20062100", "20772104")] {
        let result = replay_host_result(false, Some(CallMode::TtsMic), |mut hu, _, _| async move {
            identify(&mut hu, first).await;
            expect(&mut hu, MODULE_STATUS).await;
            identify(&mut hu, next).await;
        })
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("profile mismatch after Ready"),
            "{first} -> {next}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn standalone_honda_prompt_releases_navi_before_native_grant() {
    replay("20772104", |mut hu, session, host| async move {
        let sink = host.outlet.sink();
        sink.navi(openlife_md::Navi::Pcm {
            timestamp_ms: 0,
            data: vec![1, 2],
        });
        status(&mut hu, proto::NAVI_MODULE, proto::NAVI_RUNNING).await;
        expect(&mut hu, NAVI_TTS_INIT).await;
        expect(&mut hu, NAVI_TTS_DATA).await;

        let native = session.acquire_native();
        let ((), native) = tokio::join!(
            async {
                expect(&mut hu, NAVI_TTS_END).await;
                status(&mut hu, proto::NAVI_MODULE, proto::NAVI_IDLE).await;
            },
            native,
        );
        let native = native.unwrap();
        native.release().await.unwrap();
        for _ in 0..6 {
            let chunk = frame::read_chunk(&mut hu).await.unwrap().unwrap();
            let _ = frame::decode(chunk.channel, &chunk.body).unwrap();
        }
        sync_input(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn changing_call_mode_mid_call_only_affects_the_next_call() {
    replay("20772104", |mut hu, session, host| async move {
        let start = || {
            Call(Start {
                muted: false,
                microphone: true,
            })
        };
        session.send(start()).await.unwrap();
        status(&mut hu, proto::NAVI_MODULE, 1).await;
        assert_eq!(
            expect(&mut hu, NAVI_TTS_INIT).await,
            proto::media_init(16_000, 1)
        );

        host.audio.lock().unwrap().call = Some(CallMode::MediaMic);
        session
            .send(Call(Pcm {
                timestamp_ms: 0,
                data: vec![1, 2],
            }))
            .await
            .unwrap();
        assert_eq!(expect(&mut hu, NAVI_TTS_DATA).await, [1, 2]);
        session.send(Call(End)).await.unwrap();
        expect(&mut hu, NAVI_TTS_END).await;
        status(&mut hu, proto::NAVI_MODULE, 0).await;

        session.send(start()).await.unwrap();
        status(&mut hu, proto::VR_MODULE, 1).await;
        assert_eq!(
            expect(&mut hu, MEDIA_INIT).await,
            proto::media_init(48_000, 2)
        );
        expect(&mut hu, MIC_RECOG_START).await;
        session.send(Call(End)).await.unwrap();
        expect(&mut hu, MIC_RECORD_END).await;
        expect(&mut hu, MEDIA_STOP).await;
        status(&mut hu, proto::VR_MODULE, 0).await;
        sync_input(&mut hu).await;
    })
    .await;
}

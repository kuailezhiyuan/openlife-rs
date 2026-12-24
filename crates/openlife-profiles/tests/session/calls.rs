use super::*;
use openlife_md::{
    AssistantCommand,
    CallCommand::*,
    CallMode,
    HostCommand::{Assistant, Call, Navigation, PhoneState},
    PhoneState::{Active, Idle, Reset},
};

async fn status(hu: &mut DuplexStream, module: i32, value: i32) {
    assert_eq!(
        expect(hu, MODULE_STATUS).await,
        proto::module_status(module, value)
    );
}

#[tokio::test(start_paused = true)]
async fn only_20772104_recovers_once_after_bluetooth_hangup() {
    for channel in ["20772104", "20772105", "20062100"] {
        replay(channel, |mut hu, session, host| async move {
            for event in [Active, Reset, Idle] {
                session.send(PhoneState(event)).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            sync_input(&mut hu).await;
            for event in [Active, Active, Idle, Idle] {
                session.send(PhoneState(event)).await.unwrap();
            }
            if channel == "20772104" {
                status(&mut hu, proto::VR_MODULE, 0).await;
                expect(&mut hu, VR_AUDIO_INTERRUPT).await;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            sync_input(&mut hu).await;
            assert!(host.sources.lock().unwrap().is_empty());
            assert!(host.presses.lock().unwrap().is_empty());
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_departing_phone_cancels_hangup_recovery_while_audio_drains() {
    replay_call(
        "20772104",
        CallMode::MediaMic,
        |mut hu, session, _| async move {
            session.send(PhoneState(Active)).await.unwrap();
            session
                .send(Call(Start {
                    microphone: false,
                    muted: false,
                }))
                .await
                .unwrap();
            status(&mut hu, proto::VR_MODULE, 1).await;
            expect(&mut hu, MEDIA_INIT).await;
            session.send(PhoneState(Idle)).await.unwrap();
            session.send(PhoneState(Reset)).await.unwrap();
            session.send(Call(End)).await.unwrap();
            expect(&mut hu, MEDIA_STOP).await;
            status(&mut hu, proto::VR_MODULE, 0).await;
            sync_input(&mut hu).await;
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_recovers_after_both_phone_and_audio_end_in_either_order() {
    for phone_first in [false, true] {
        replay_call(
            "20772104",
            CallMode::MediaMic,
            |mut hu, session, _| async move {
                session.send(PhoneState(Active)).await.unwrap();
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
                    session.send(PhoneState(Idle)).await.unwrap();
                }
                session.send(Call(End)).await.unwrap();
                expect(&mut hu, MIC_RECORD_END).await;
                expect(&mut hu, MEDIA_STOP).await;
                status(&mut hu, proto::VR_MODULE, 0).await;
                if !phone_first {
                    sync_input(&mut hu).await;
                    session.send(PhoneState(Idle)).await.unwrap();
                }
                // The normal call release and Honda hangup recovery are independent.
                status(&mut hu, proto::VR_MODULE, 0).await;
                expect(&mut hu, VR_AUDIO_INTERRUPT).await;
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
        session.send(PhoneState(Active)).await.unwrap();
        session.send(PhoneState(Idle)).await.unwrap();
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
async fn a_late_channel_id_only_changes_the_next_calls_navi_requirement() {
    for (first, next) in [("20772104", "20062100"), ("20062100", "20772104")] {
        replay_call(first, CallMode::TtsMic, |mut hu, session, _| async move {
            for channel in [first, next] {
                session
                    .send(Call(Start {
                        muted: false,
                        microphone: true,
                    }))
                    .await
                    .unwrap();
                status(&mut hu, proto::VR_MODULE, 1).await;
                expect(&mut hu, MIC_RECOG_START).await;
                if channel == "20772104" {
                    status(&mut hu, proto::NAVI_MODULE, 1).await;
                }
                expect(&mut hu, NAVI_TTS_INIT).await;
                if channel == first {
                    identify(&mut hu, next).await;
                }
                session.send(Call(End)).await.unwrap();
                expect(&mut hu, NAVI_TTS_END).await;
                if channel == "20772104" {
                    status(&mut hu, proto::NAVI_MODULE, 0).await;
                }
                expect(&mut hu, MIC_RECORD_END).await;
                status(&mut hu, proto::VR_MODULE, 0).await;
            }
            sync_input(&mut hu).await;
        })
        .await;
    }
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

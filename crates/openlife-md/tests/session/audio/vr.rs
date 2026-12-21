use super::super::transport::{confirm_info, gated_info, Gated};
use super::*;
use crate::{
    AssistantMode::VrHalfDuplex,
    CallCommand,
    HostCommand::{Call, PhoneState},
    PhoneState::{Active, Idle},
};

async fn vr_status(car: &mut Car, state: i32) {
    assert_eq!(
        car.expect(MODULE_STATUS).await.body,
        proto::module_status(proto::VR_MODULE, state)
    );
}

#[tokio::test(start_paused = true)]
async fn phone_edges_share_the_fifo_and_reassert_idle_once_after_the_last_write() {
    let host = &Host::default();
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            for state in [Idle, Active, Active, Idle, Idle] {
                session.try_send(PhoneState(state)).unwrap();
            }
            // Commands and phone state occupy the same eight FIFO slots.
            for _ in 0..3 {
                session.try_send(HostCommand::Microphone(false)).unwrap();
            }
            assert!(matches!(
                session.try_send(PhoneState(Active)),
                Err(TrySendError::Full(PhoneState(Active)))
            ));
            car.expect_silence(Duration::from_millis(25)).await;
            confirm_info(&mut car, info).await;
            for _ in 0..3 {
                vr_status(&mut car, 0).await;
                let write = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(100)).await;
                write.send(Ok(())).unwrap();
            }
            let idle = Instant::now();
            car.expect_silence(Duration::from_secs(1)).await;
            session.send(PhoneState(Idle)).await.unwrap();
            vr_status(&mut car, 0).await;
            assert_eq!(idle.elapsed(), Duration::from_secs(2));
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect_silence(Duration::from_millis(50)).await;
            assert!(host.calls.lock().unwrap().is_empty());
            assert!(host.turns.lock().unwrap().is_empty());
            assert_eq!(*host.releases.lock().unwrap(), 0);
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn phone_idle_before_telephony_end_waits_for_the_call_to_drain() {
    let host = &Host::with_call_mode(CallMode::DownlinkOnly);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        session.send(PhoneState(Active)).await.unwrap();
        session
            .try_send(Call(CallCommand::Start {
                microphone: false,
                muted: false,
            }))
            .unwrap();
        car.expect(NAVI_TTS_INIT).await;
        session.send(PhoneState(Idle)).await.unwrap();
        car.expect_silence(Duration::from_millis(200)).await;
        session.try_send(Call(CallCommand::End)).unwrap();
        car.expect(NAVI_TTS_END).await;
        for _ in 0..3 {
            vr_status(&mut car, 0).await;
        }
        assert_eq!(
            *host.calls.lock().unwrap(),
            [Some(CallMode::DownlinkOnly), None]
        );
        let released = Instant::now();
        car.expect_silence(Duration::from_secs(1)).await;
        vr_status(&mut car, 0).await;
        assert_eq!(released.elapsed(), Duration::from_secs(2));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn new_call_or_vr_use_cancels_recovery_even_if_capture_has_already_ended() {
    for next in [
        None,
        Some(HostCommand::Microphone(true)),
        Some(Assistant(Start { microphone: true })),
    ] {
        let host = &Host::with_assistant_mode(VrHalfDuplex);
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            session.send(PhoneState(Idle)).await.unwrap();
            session.send(PhoneState(Active)).await.unwrap();
            car.expect_silence(Duration::from_millis(20)).await;
            session.send(PhoneState(Idle)).await.unwrap();
            for _ in 0..3 {
                vr_status(&mut car, 0).await;
            }
            if let Some(start) = next {
                let assistant = matches!(start, Assistant(_));
                session.send(start).await.unwrap();
                if assistant {
                    car.expect(MIC_RECOG_START).await;
                    vr_status(&mut car, 1).await;
                } else {
                    vr_status(&mut car, 1).await;
                    car.expect(MIC_RECOG_START).await;
                }
                let stop = if assistant {
                    Assistant(End)
                } else {
                    HostCommand::Microphone(false)
                };
                session.send(stop).await.unwrap();
                car.expect(MIC_RECORD_END).await;
                vr_status(&mut car, 0).await;
            } else {
                session.send(PhoneState(Active)).await.unwrap();
            }
            car.expect_silence(Duration::from_millis(2050)).await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_phone_idle_edge_cannot_reset_live_recording_or_playback() {
    for recording in [false, true] {
        let host = &Host::with_assistant_mode(VrHalfDuplex);
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            if recording {
                session.send(HostCommand::Microphone(true)).await.unwrap();
                vr_status(&mut car, 1).await;
                car.expect(MIC_RECOG_START).await;
            } else {
                for cmd in [Start { microphone: false }, Reply, pcm()] {
                    session.send(Assistant(cmd)).await.unwrap();
                }
                vr_status(&mut car, 1).await;
                car.expect(VR_INIT).await;
                car.expect(VR_DATA).await;
            }
            session.send(PhoneState(Active)).await.unwrap();
            session.send(PhoneState(Idle)).await.unwrap();
            car.expect_silence(Duration::from_millis(2050)).await;
            assert_eq!(*host.releases.lock().unwrap(), 0);
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn natural_vr_finish_holds_after_idle_confirmation_and_releases_after_interrupt() {
    let host = &Host::with_assistant_mode(VrHalfDuplex);
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for cmd in [Start { microphone: false }, Reply, pcm(), Finish] {
                session.try_send(Assistant(cmd)).unwrap();
            }
            for id in [MODULE_STATUS, VR_INIT, VR_DATA] {
                car.expect(id).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            }
            vr_status(&mut car, 0).await;
            car.expect_silence(Duration::from_millis(300)).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            let confirmed = Instant::now();
            car.expect_silence(Duration::from_secs(1)).await;
            session.send(Assistant(Finish)).await.unwrap();
            for id in [VR_STOP, VR_AUDIO_INTERRUPT] {
                assert!(car.expect(id).await.body.is_empty());
                if id == VR_STOP {
                    assert_eq!(confirmed.elapsed(), Duration::from_secs(2));
                }
                let write = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(10)).await;
                assert_eq!(*host.releases.lock().unwrap(), 0);
                assert!(!host.turns.lock().unwrap().contains(&None));
                write.send(Ok(())).unwrap();
            }
            car.expect_silence(Duration::from_millis(10)).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
        },
    )
    .await
    .unwrap();
}

async fn hold_vr(car: &mut Car, session: &SessionHandle, end: AssistantCommand) {
    for cmd in [Start { microphone: false }, Reply, pcm(), end] {
        session.send(Assistant(cmd)).await.unwrap();
    }
    vr_status(car, 1).await;
    car.expect(VR_INIT).await;
    car.expect(VR_DATA).await;
    vr_status(car, 0).await;
}

#[tokio::test(start_paused = true)]
async fn next_vr_segment_replaces_the_player_only_on_valid_pcm() {
    for finish in [false, true] {
        let host = &Host::with_assistant_mode(VrHalfDuplex);
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            hold_vr(&mut car, &session, if finish { Finish } else { ReplyEnded }).await;
            if finish {
                let count = host.turns.lock().unwrap().len();
                session
                    .send(Assistant(Start { microphone: false }))
                    .await
                    .unwrap();
                car.expect_silence(Duration::from_millis(1)).await;
                assert_eq!(
                    &host.turns.lock().unwrap()[count..],
                    &[Some(crate::AssistantState {
                        mode: VrHalfDuplex,
                        microphone_active: false,
                        reply_active: false,
                    })]
                );
            }
            session.send(Assistant(Reply)).await.unwrap();
            session
                .send(Assistant(Data {
                    timestamp_ms: 0,
                    data: vec![1],
                }))
                .await
                .unwrap();
            car.expect_silence(Duration::from_millis(500)).await;
            session.send(Assistant(pcm())).await.unwrap();
            vr_status(&mut car, 1).await;
            car.expect(VR_STOP).await;
            car.expect(VR_INIT).await;
            assert_eq!(car.expect(VR_DATA).await.body, [2, 3]);
            car.expect_silence(Duration::from_millis(1600)).await;
            assert!(!host.turns.lock().unwrap().contains(&None));
            session.send(Assistant(End)).await.unwrap();
            vr_status(&mut car, 0).await;
            car.expect(VR_STOP).await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn next_reply_survives_the_previous_vr_tail_expiring_before_its_first_pcm() {
    let host = &Host::with_assistant_mode(VrHalfDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        hold_vr(&mut car, &session, ReplyEnded).await;
        let idle = Instant::now();
        car.expect_silence(Duration::from_millis(500)).await;
        session.send(Assistant(Reply)).await.unwrap();
        car.expect(VR_STOP).await;
        assert_eq!(idle.elapsed(), Duration::from_secs(2));
        car.expect(VR_AUDIO_INTERRUPT).await;
        car.expect_silence(Duration::from_millis(50)).await;
        assert_eq!(*host.releases.lock().unwrap(), 1);
        assert!(!host.turns.lock().unwrap().contains(&None));

        session.send(Assistant(pcm())).await.unwrap();
        vr_status(&mut car, 1).await;
        assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(16_000, 1));
        assert_eq!(car.expect(VR_DATA).await.body, [2, 3]);
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn hard_cancel_or_call_takeover_stops_held_vr_immediately_without_late_interrupt() {
    for next in [
        Assistant(End),
        Call(CallCommand::Start {
            microphone: false,
            muted: false,
        }),
    ] {
        let host = &Host::with_assistant_mode(VrHalfDuplex);
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            hold_vr(&mut car, &session, Finish).await;
            let takeover = matches!(next, Call(_));
            let now = Instant::now();
            session.send(next).await.unwrap();
            car.expect(VR_STOP).await;
            if takeover {
                car.expect(NAVI_TTS_INIT).await;
            }
            assert_eq!(now.elapsed(), Duration::ZERO);
            car.expect_silence(Duration::from_millis(2050)).await;
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
            assert_eq!(*host.releases.lock().unwrap(), 1);
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn navigation_preempts_a_vr_tail_without_ending_ch4_or_losing_the_first_packet() {
    for send_format in [true, false] {
        let host = &Host::with_assistant_mode(VrHalfDuplex);
        let sink = host.outlet.sink();
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            hold_vr(&mut car, &session, Finish).await;
            let now = Instant::now();
            if send_format {
                sink.navi(Navi::Format {
                    rate: 16_000,
                    channels: 1,
                });
            }
            sink.navi(Navi::Pcm {
                timestamp_ms: 0,
                data: vec![4, 5],
            });
            car.expect(VR_STOP).await;
            car.expect(NAVI_TTS_INIT).await;
            assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [4, 5]);
            assert_eq!(now.elapsed(), Duration::ZERO);
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
            car.expect(NAVI_TTS_END).await;
            car.expect_silence(Duration::from_millis(600)).await;
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn queued_phone_change_cancels_idle_repeat_during_a_module_write() {
    for change in [Active, crate::PhoneState::Reset] {
        let (tx, mut gates) = mpsc::channel(1);
        Host::default()
            .connect_with(
                65536,
                |pipe| Gated(pipe, tx),
                |mut car, session, _| async move {
                    let info = gated_info(&mut car, &mut gates).await;
                    confirm_info(&mut car, info).await;
                    session.try_send(PhoneState(Active)).unwrap();
                    session.try_send(PhoneState(Idle)).unwrap();
                    for _ in 0..3 {
                        vr_status(&mut car, 0).await;
                        gates.recv().await.unwrap().send(Ok(())).unwrap();
                    }
                    car.expect_silence(Duration::from_millis(1900)).await;
                    session
                        .try_send(HostCommand::Navigation(HostNavigation::RouteStarted(
                            RouteId(1),
                        )))
                        .unwrap();
                    car.expect(MODULE_STATUS).await;
                    let module = gates.recv().await.unwrap();
                    session.try_send(PhoneState(change)).unwrap();
                    car.expect_silence(Duration::from_millis(200)).await;
                    module.send(Ok(())).unwrap();
                    car.expect_silence(Duration::from_millis(100)).await;
                },
            )
            .await
            .unwrap();
    }
}

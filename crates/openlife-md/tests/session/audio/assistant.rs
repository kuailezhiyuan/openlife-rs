use super::super::transport::{confirm_info, gated_info, Gated};
use super::*;
use crate::{AssistantMode::*, AssistantState, CallCommand, HostCommand::Call};

fn duplex(microphone: bool) -> AssistantCommand {
    Start {
        mode: Some(VrFullDuplex),
        microphone,
    }
}

fn pcm() -> AssistantCommand {
    Data {
        timestamp_ms: 20,
        data: vec![2, 3],
    }
}

#[tokio::test(start_paused = true)]
async fn duplex_directions_and_segments_change_independently() {
    let host = &Host::default();
    host.connect(65536, |mut car, session, mic| async move {
        car.introduce("20062100").await;
        for command in [
            duplex(false),
            Reply,
            Reply,
            Microphone(true),
            pcm(),
            ReplyEnded,
            ReplyEnded,
        ] {
            session.send(Assistant(command)).await.unwrap();
        }
        for id in [MODULE_STATUS, VR_INIT, MIC_RECOG_START, VR_DATA, VR_STOP] {
            car.expect(id).await;
        }
        mic_block(&mut car, &[7, 8]).await;
        for command in [Reply, Microphone(false), Microphone(false), pcm(), End] {
            session.send(Assistant(command)).await.unwrap();
        }
        for id in [VR_INIT, MIC_RECORD_END, VR_DATA, VR_STOP, MODULE_STATUS] {
            car.expect(id).await;
        }
        mic_block(&mut car, &[5, 6]).await;
        assert_eq!(*mic.heard.lock().unwrap(), [7, 8]);
        let state = |microphone_active, reply_active| {
            Some(AssistantState {
                mode: VrFullDuplex,
                microphone_active,
                reply_active,
            })
        };
        assert_eq!(
            *host.turns.lock().unwrap(),
            [
                state(false, false),
                state(false, true),
                state(true, true),
                state(true, false),
                state(true, true),
                state(false, true),
                None
            ]
        );
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancelled_empty_turn_releases_without_vr_writes() {
    let host = &Host::default();
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for command in [duplex(false), duplex(true), End] {
            session.send(Assistant(command)).await.unwrap();
        }
        car.expect_silence(Duration::from_millis(20)).await;
        assert_eq!(
            *host.turns.lock().unwrap(),
            [
                Some(AssistantState {
                    mode: VrFullDuplex,
                    microphone_active: false,
                    reply_active: false,
                }),
                None
            ]
        );
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn takeover_waits_for_duplex_stop_mic_end_and_idle_before_call_init() {
    let host = &Host::default();
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for command in [
                Assistant(duplex(true)),
                Assistant(Reply),
                Call(CallCommand::start(Some(CallMode::Muted), false)),
                Assistant(pcm()),
                Call(CallCommand::End),
                Call(CallCommand::start(None, false)),
            ] {
                session.send(command).await.unwrap();
            }
            for id in [
                MODULE_STATUS,
                MIC_RECOG_START,
                VR_INIT,
                VR_DATA,
                VR_STOP,
                MIC_RECORD_END,
                MODULE_STATUS,
            ] {
                car.expect(id).await;
                let gate = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(10)).await;
                assert!(!host.turns.lock().unwrap().contains(&None));
                gate.send(Ok(())).unwrap();
            }
            car.expect(NAVI_TTS_INIT).await;
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
            gates.recv().await.unwrap().send(Ok(())).unwrap();
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn standalone_recorder_keeps_navigation_and_releases_on_stop_or_takeover() {
    for takeover in [false, true] {
        let host = &Host::default();
        let sink = host.outlet.sink();
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            for _ in 0..2 {
                session.send(HostCommand::Microphone(true)).await.unwrap();
            }
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, 1)
            );
            car.expect(MIC_RECOG_START).await;
            sink.navi(Navi::Pcm {
                timestamp_ms: 0,
                data: vec![4, 5],
            });
            car.expect(NAVI_TTS_INIT).await;
            car.expect(NAVI_TTS_DATA).await;
            sink.navi(Navi::Ended);
            car.expect(NAVI_TTS_END).await;
            session
                .send(if takeover {
                    Call(CallCommand::start(None, false))
                } else {
                    HostCommand::Microphone(false)
                })
                .await
                .unwrap();
            car.expect(MIC_RECORD_END).await;
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, 0)
            );
            if takeover {
                car.expect(NAVI_TTS_INIT).await;
            }
            car.expect_silence(Duration::from_millis(10)).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
            assert!(host.turns.lock().unwrap().is_empty());
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn failed_tts_end_does_not_report_release_or_reopen_mic() {
    let host = &Host::default();
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    let result = host
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                for command in [
                    Start {
                        mode: Some(TtsHalfDuplex),
                        microphone: false,
                    },
                    Reply,
                    pcm(),
                    End,
                    duplex(true),
                ] {
                    session.send(Assistant(command)).await.unwrap();
                }
                car.expect(NAVI_TTS_INIT).await;
                car.expect(NAVI_TTS_DATA).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                car.expect(NAVI_TTS_END).await;
                car.expect_silence(Duration::from_millis(30)).await;
                gates
                    .recv()
                    .await
                    .unwrap()
                    .send(Err(ErrorKind::BrokenPipe.into()))
                    .unwrap();
                assert_eq!(
                    car.pipe.read_u8().await.unwrap_err().kind(),
                    ErrorKind::UnexpectedEof
                );
            },
        )
        .await;
    assert!(result.unwrap_err().to_string().contains("confirm write"));
    assert!(
        host.turns
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .unwrap()
            .reply_active
    );
}

#[tokio::test(start_paused = true)]
async fn empty_or_invalid_profile_writes_do_not_announce_playback() {
    for channels in [None, Some(0)] {
        let host = &Host::with_assistant(if channels.is_none() {
            |_| Vec::new()
        } else {
            |command| match command {
                Reply => vec![
                    ReportVrModule(VrStatus::Running),
                    VrInit {
                        rate: 16_000,
                        channels: 0,
                    },
                ],
                _ => Vec::new(),
            }
        });
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            for command in [
                Start {
                    mode: None,
                    microphone: false,
                },
                Reply,
                pcm(),
                End,
            ] {
                session.send(Assistant(command)).await.unwrap();
            }
            car.expect_silence(Duration::from_millis(20)).await;
            assert_eq!(
                *host.turns.lock().unwrap(),
                [
                    Some(AssistantState {
                        mode: VrHalfDuplex,
                        microphone_active: false,
                        reply_active: false,
                    }),
                    None
                ]
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn oversized_plugin_pcm_does_not_break_the_turn() {
    let host = &Host::with_assistant(|cmd| match cmd {
        Reply => vec![VrInit {
            rate: 16_000,
            channels: 1,
        }],
        Data { timestamp_ms, .. } => vec![VrData {
            timestamp_ms,
            data: vec![0; frame::max_body(frame::VR) as usize + 1],
        }],
        End => vec![VrStop],
        _ => Vec::new(),
    });
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for command in [
            Start {
                mode: None,
                microphone: false,
            },
            Reply,
            pcm(),
            End,
        ] {
            session.send(Assistant(command)).await.unwrap();
        }
        car.expect(VR_INIT).await;
        car.expect(VR_STOP).await;
        car.expect_silence(Duration::from_millis(20)).await;
        assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn tts_timeout_counts_from_last_confirmed_pcm_and_does_not_end_turn() {
    let host = &Host::default();
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for command in [
                Start {
                    mode: Some(TtsHalfDuplex),
                    microphone: false,
                },
                Reply,
                pcm(),
                pcm(),
            ] {
                session.send(Assistant(command)).await.unwrap();
            }
            car.expect(NAVI_TTS_INIT).await;
            car.expect(NAVI_TTS_DATA).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(NAVI_TTS_DATA).await;
            let tail = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(800)).await;
            let confirmed = Instant::now();
            tail.send(Ok(())).unwrap();
            car.expect(NAVI_TTS_END).await;
            assert_eq!(confirmed.elapsed(), Duration::from_millis(700));
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect_silence(Duration::from_millis(10)).await;
            assert!(
                !host
                    .turns
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .unwrap()
                    .reply_active
            );
            session.send(Assistant(End)).await.unwrap();
            car.expect_silence(Duration::from_millis(10)).await;
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
        },
    )
    .await
    .unwrap();
}

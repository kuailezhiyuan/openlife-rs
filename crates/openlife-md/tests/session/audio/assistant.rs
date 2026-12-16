use super::super::transport::{confirm_info, gated_info, Gated};
use super::*;
use crate::{AssistantMode::*, AssistantState, CallCommand, HostCommand::Call};

#[tokio::test(start_paused = true)]
async fn duplex_directions_and_segments_change_independently() {
    let host = &Host::with_assistant_mode(VrFullDuplex);
    host.connect(65536, |mut car, session, mic| async move {
        car.introduce("20062100").await;
        for command in [
            Start { microphone: false },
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
    let host = &Host::with_assistant_mode(VrFullDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for command in [Start { microphone: false }, Start { microphone: true }, End] {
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
    let host = &Host::with_assistant_mode(VrFullDuplex);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for command in [
                Assistant(Start { microphone: true }),
                Assistant(Reply),
                Call(CallCommand::Start {
                    muted: true,
                    microphone: false,
                }),
                Assistant(pcm()),
                Call(CallCommand::End),
                Call(CallCommand::Start {
                    muted: false,
                    microphone: false,
                }),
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
                if id == VR_STOP {
                    assert_eq!(
                        *host.calls.lock().unwrap(),
                        [Some(CallMode::Muted), None, Some(CallMode::DownlinkOnly)]
                    );
                }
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
                    Call(CallCommand::Start {
                        muted: false,
                        microphone: false,
                    })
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
async fn failed_natural_tts_end_does_not_report_release_or_reopen_mic() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    let result = host
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                for command in [Start { microphone: false }, Reply, pcm(), Finish] {
                    session.send(Assistant(command)).await.unwrap();
                }
                car.expect(NAVI_TTS_INIT).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                car.expect(NAVI_TTS_DATA).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                car.expect(NAVI_TTS_END).await;
                session
                    .send(Assistant(Start { microphone: true }))
                    .await
                    .unwrap();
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
async fn commands_outside_a_turn_and_invalid_reply_formats_do_not_announce_playback() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for command in [
            Microphone(true),
            Reply,
            pcm(),
            End,
            Start { microphone: false },
            ReplyAt { rate: 0 },
            ReplyAt { rate: u32::MAX },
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
                    mode: TtsHalfDuplex,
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
async fn malformed_pcm_is_dropped_without_breaking_the_turn() {
    for (mode, channel) in [(VrHalfDuplex, frame::VR), (TtsHalfDuplex, frame::TTS)] {
        let host = &Host::with_assistant_mode(mode);
        host.connect(65536, |mut car, session, _| async move {
            car.introduce("20062100").await;
            let tts = mode == TtsHalfDuplex;
            let reply = if tts { ReplyAt { rate: 24_000 } } else { Reply };
            for command in [
                Start { microphone: false },
                reply,
                Data {
                    timestamp_ms: 1,
                    data: Vec::new(),
                },
                Data {
                    timestamp_ms: 2,
                    data: vec![1],
                },
                Data {
                    timestamp_ms: 3,
                    data: vec![0; frame::max_body(channel) as usize + 2],
                },
            ] {
                session.send(Assistant(command)).await.unwrap();
            }
            car.expect_silence(Duration::from_millis(20)).await;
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
            session.send(Assistant(pcm())).await.unwrap();
            session.send(Assistant(End)).await.unwrap();
            if tts {
                assert_eq!(
                    car.expect(NAVI_TTS_INIT).await.body,
                    proto::media_init(24_000, 1)
                );
                assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [2, 3]);
                car.expect(NAVI_TTS_END).await;
            } else {
                car.expect(MODULE_STATUS).await;
                car.expect(VR_INIT).await;
                assert_eq!(car.expect(VR_DATA).await.body, [2, 3]);
                car.expect(VR_STOP).await;
                car.expect(MODULE_STATUS).await;
            }
            car.expect_silence(Duration::from_millis(20)).await;
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
        })
        .await
        .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn tts_timeout_counts_from_last_confirmed_pcm_and_does_not_end_turn() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for command in [Start { microphone: false }, Reply, pcm(), pcm()] {
                session.send(Assistant(command)).await.unwrap();
            }
            car.expect(NAVI_TTS_INIT).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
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

#[tokio::test(start_paused = true)]
async fn invalid_rate_keeps_playback_and_a_due_timeout_precedes_the_next_format() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for cmd in [
            Start { microphone: false },
            ReplyAt { rate: 24_000 },
            pcm(),
            ReplyAt { rate: 0 },
        ] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        assert_eq!(
            car.expect(NAVI_TTS_INIT).await.body,
            proto::media_init(24_000, 1)
        );
        car.expect(NAVI_TTS_DATA).await;
        car.expect_silence(Duration::from_millis(10)).await;
        assert!(
            host.turns
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .unwrap()
                .reply_active
        );
        // Queue the next segment before the session is polled at the new time.
        session
            .try_send(Assistant(ReplyAt { rate: 22_050 }))
            .unwrap();
        session.try_send(Assistant(pcm())).unwrap();
        tokio::time::advance(Duration::from_millis(691)).await;
        car.expect(NAVI_TTS_END).await;
        assert_eq!(
            car.expect(NAVI_TTS_INIT).await.body,
            proto::media_init(22_050, 1)
        );
        car.expect(NAVI_TTS_DATA).await;
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn finish_releases_an_empty_tts_reply_without_waiting_for_a_player() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for cmd in [Start { microphone: false }, Reply, Finish, Finish] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        car.expect_silence(Duration::from_millis(1)).await;
        assert!(matches!(
            host.turns.lock().unwrap().as_slice(),
            [Some(_), None]
        ));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn finish_waits_for_confirmed_pcm_then_holds_once_and_releases_after_tts_end() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for cmd in [Start { microphone: false }, Reply, pcm(), pcm(), Finish] {
                session.send(Assistant(cmd)).await.unwrap();
            }
            car.expect(NAVI_TTS_INIT).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(NAVI_TTS_DATA).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(NAVI_TTS_DATA).await;
            let tail = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(1600)).await;
            let confirmed = Instant::now();
            tail.send(Ok(())).unwrap();
            car.expect_silence(Duration::from_millis(800)).await;
            session.send(Assistant(Finish)).await.unwrap();
            car.expect(NAVI_TTS_END).await;
            assert_eq!(confirmed.elapsed(), Duration::from_millis(1500));
            assert!(host.states.lock().unwrap().last().unwrap().prompt_active);
            assert!(!host.turns.lock().unwrap().contains(&None));
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect_silence(Duration::from_millis(1)).await;
            assert!(!host.states.lock().unwrap().last().unwrap().prompt_active);
            assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
        },
    )
    .await
    .unwrap();
}

async fn finish_tts_reply(car: &mut Car, session: &SessionHandle) {
    for cmd in [Start { microphone: false }, Reply, pcm(), Finish] {
        session.send(Assistant(cmd)).await.unwrap();
    }
    car.expect(NAVI_TTS_INIT).await;
    car.expect(NAVI_TTS_DATA).await;
}

#[tokio::test(start_paused = true)]
async fn finish_allows_pcm_to_resume_until_expiry_then_requires_a_fresh_player() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        finish_tts_reply(&mut car, &session).await;
        car.expect_silence(Duration::from_millis(1000)).await;
        for cmd in [Start { microphone: false }, pcm()] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        car.expect(NAVI_TTS_DATA).await;
        assert!(!host.turns.lock().unwrap().contains(&None));
        car.expect_silence(Duration::from_millis(300)).await;
        let finished = Instant::now();
        session.send(Assistant(Finish)).await.unwrap();
        car.expect(NAVI_TTS_END).await;
        assert_eq!(finished.elapsed(), Duration::from_millis(1500));
        car.expect_silence(Duration::from_millis(1)).await;
        assert_eq!(host.turns.lock().unwrap().last(), Some(&None));

        let next = Instant::now();
        finish_tts_reply(&mut car, &session).await;
        session.send(Assistant(End)).await.unwrap();
        car.expect(NAVI_TTS_END).await;
        assert_eq!(next.elapsed(), Duration::ZERO);
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn tts_hold_reuses_pcm_but_reinitializes_on_rate_change_and_cancels_on_end() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        for cmd in [Start { microphone: false }, Reply, pcm(), ReplyEnded] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        car.expect(NAVI_TTS_INIT).await;
        car.expect(NAVI_TTS_DATA).await;
        car.expect_silence(Duration::from_millis(1000)).await;
        session.send(Assistant(pcm())).await.unwrap();
        car.expect(NAVI_TTS_DATA).await;
        let stopped = Instant::now();
        session.send(Assistant(ReplyEnded)).await.unwrap();
        car.expect_silence(Duration::from_millis(800)).await;
        session.send(Assistant(ReplyEnded)).await.unwrap();
        car.expect(NAVI_TTS_END).await;
        assert_eq!(stopped.elapsed(), Duration::from_millis(1500));
        for cmd in [Reply, pcm()] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        car.expect(NAVI_TTS_INIT).await;
        car.expect(NAVI_TTS_DATA).await;
        assert!(!host.turns.lock().unwrap().contains(&None));
        let now = Instant::now();
        for cmd in [ReplyEnded, ReplyAt { rate: 24000 }, pcm(), ReplyEnded, End] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        car.expect(NAVI_TTS_END).await;
        assert_eq!(
            car.expect(NAVI_TTS_INIT).await.body,
            proto::media_init(24000, 1)
        );
        car.expect(NAVI_TTS_DATA).await;
        car.expect(NAVI_TTS_END).await;
        assert_eq!(now.elapsed(), Duration::ZERO);
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn navigation_and_standalone_capture_can_preempt_a_finishing_turn() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    let sink = host.outlet.sink();
    host.connect(65536, |mut car, session, mic| async move {
        car.introduce("20062100").await;
        finish_tts_reply(&mut car, &session).await;
        sink.navi(Navi::Ended);
        car.expect_silence(Duration::from_millis(10)).await;
        let now = Instant::now();
        sink.navi(Navi::Pcm {
            timestamp_ms: 0,
            data: vec![4, 5],
        });
        car.expect(NAVI_TTS_END).await;
        car.expect(NAVI_TTS_INIT).await;
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [4, 5]);
        assert_eq!(now.elapsed(), Duration::ZERO);
        assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
        sink.navi(Navi::Ended);
        car.expect(NAVI_TTS_END).await;
        assert_eq!(now.elapsed(), Duration::from_millis(1500));

        let now = Instant::now();
        finish_tts_reply(&mut car, &session).await;
        session.send(HostCommand::Microphone(true)).await.unwrap();
        car.expect(NAVI_TTS_END).await;
        car.expect(MODULE_STATUS).await;
        car.expect(MIC_RECOG_START).await;
        assert_eq!(now.elapsed(), Duration::ZERO);
        assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
        mic_block(&mut car, &[6, 7]).await;
        assert_eq!(*mic.heard.lock().unwrap(), [6, 7]);
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn call_preempts_a_held_reply_without_a_stale_tts_stop() {
    let host = &Host::with_assistant_mode(TtsHalfDuplex);
    host.connect(65536, |mut car, session, _| async move {
        car.introduce("20062100").await;
        finish_tts_reply(&mut car, &session).await;
        car.expect_silence(Duration::from_millis(10)).await;
        let now = Instant::now();
        session
            .send(Call(CallCommand::Start {
                muted: false,
                microphone: false,
            }))
            .await
            .unwrap();
        car.expect(NAVI_TTS_END).await;
        car.expect(NAVI_TTS_INIT).await;
        assert_eq!(now.elapsed(), Duration::ZERO);
        assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
        car.expect_silence(Duration::from_millis(1510)).await;
        session.send(Call(CallCommand::End)).await.unwrap();
        car.expect(NAVI_TTS_END).await;
    })
    .await
    .unwrap();
}

use super::*;
use openlife_md::{AssistantCommand::*, HostCommand::Assistant, InputEvent, PhoneState};
use tokio::time::advance;

async fn mic_block(hu: &mut DuplexStream, bytes: &[u8]) {
    send(hu, VR_MIC_DATA, bytes).await;
    sync_input(hu).await;
}

#[tokio::test(start_paused = true)]
async fn voice_activation_is_shared_and_does_not_open_capture() {
    for channel in ["20772104", "20772105"] {
        replay(channel, |mut hu, _session, host| async move {
            for state in [1, 0] {
                send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, state]).await;
            }
            sync_input(&mut hu).await;
            assert_eq!(*host.presses.lock().unwrap(), [Command::Siri]);
            advance(Duration::from_millis(500)).await;
            send(&mut hu, TOUCH_HARD_KEY, &[8, 0x21]).await;
            send(&mut hu, TOUCH_HARD_KEY, &[8, 0x21]).await;
            mic_block(&mut hu, &[1, 2]).await;
            assert_eq!(
                *host.events.lock().unwrap(),
                [
                    Event::ModuleControl(proto::ModuleControl {
                        module: 4,
                        state: 1
                    }),
                    Event::ModuleControl(proto::ModuleControl {
                        module: 4,
                        state: 0
                    }),
                    Event::Input(InputEvent::Key(0x21)),
                    Event::Input(InputEvent::Key(0x21)),
                ]
            );
            assert_eq!(*host.presses.lock().unwrap(), [Command::Siri; 2]);
            assert!(host.mic.lock().unwrap().is_empty());
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn voice_sources_share_the_last_accepted_press_and_preserve_raw_events() {
    replay("20772104", |mut hu, _, host| async move {
        let vr = Event::ModuleControl(proto::ModuleControl {
            module: 4,
            state: 1,
        });
        let key = Event::Input(InputEvent::Key(0x21));
        let mut raw = Vec::new();
        for (elapsed, event, count) in [
            (0, vr.clone(), 1),
            (499, key.clone(), 1),
            (1, key, 2),
            (499, vr.clone(), 2),
            (1, vr, 3),
        ] {
            advance(Duration::from_millis(elapsed)).await;
            match &event {
                Event::ModuleControl(control) => {
                    send(&mut hu, HU_MODULE_CONTROL, &control.encode()).await
                }
                Event::Input(input) => send(&mut hu, TOUCH_HARD_KEY, &input.encode()).await,
                _ => unreachable!(),
            }
            sync_input(&mut hu).await;
            raw.push(event);
            assert_eq!(*host.events.lock().unwrap(), raw);
            assert_eq!(*host.presses.lock().unwrap(), vec![Command::Siri; count]);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn local_vr_echo_expires_at_1500ms_even_after_idle_and_leaves_the_key_live() {
    replay("20772104", |mut hu, session, host| async move {
        session
            .try_send(Assistant(Start { microphone: true }))
            .unwrap();
        start(&mut hu).await;
        advance(Duration::from_millis(100)).await;
        session.try_send(Assistant(End)).unwrap();
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 1]).await;
        sync_input(&mut hu).await;
        assert!(host.presses.lock().unwrap().is_empty());
        send(&mut hu, TOUCH_HARD_KEY, &[8, 0x21]).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.presses.lock().unwrap(), [Command::Siri]);
        for (elapsed, count) in [(1399, 1), (1, 2)] {
            advance(Duration::from_millis(elapsed)).await;
            send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 1]).await;
            sync_input(&mut hu).await;
            assert_eq!(*host.presses.lock().unwrap(), vec![Command::Siri; count]);
        }
        assert_eq!(host.events.lock().unwrap().len(), 4);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn ordinary_voice_starts_the_echo_window_and_the_snapshot_does_not_extend_it() {
    use openlife_md::{CallCommand, CallMode, HostCommand::Call};
    replay_host(
        false,
        Some(CallMode::VrDuplex),
        |mut hu, session, host| async move {
            identify(&mut hu, "20772104").await;
            expect(&mut hu, MODULE_STATUS).await;
            session
                .try_send(Call(CallCommand::Start {
                    muted: false,
                    microphone: true,
                }))
                .unwrap();
            for service in [MIC_RECOG_START, VR_MODULE_STATUS, MODULE_STATUS, VR_INIT] {
                expect(&mut hu, service).await;
            }
            let sent = tokio::time::Instant::now();
            for (elapsed, count) in [(1499, 0), (1500, 1)] {
                advance(Duration::from_millis(elapsed) - sent.elapsed()).await;
                send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 1]).await;
                sync_input(&mut hu).await;
                assert_eq!(host.presses.lock().unwrap().len(), count);
            }
        },
    )
    .await;
}

async fn status(hu: &mut DuplexStream, state: i32) {
    assert_eq!(
        expect(hu, MODULE_STATUS).await,
        proto::module_status(4, state)
    );
}

async fn start(hu: &mut DuplexStream) {
    assert!(expect(hu, MIC_RECOG_START).await.is_empty());
    status(hu, 1).await;
}

fn sample() -> openlife_md::AssistantCommand {
    Data {
        timestamp_ms: 0,
        data: vec![1, 2],
    }
}

#[tokio::test(start_paused = true)]
async fn honda_empty_replies_never_open_or_stop_the_player() {
    replay("20772104", |mut hu, session, host| async move {
        for cmd in [
            Start { microphone: false },
            Reply,
            End,
            Start { microphone: true },
            Reply,
            ReplyEnded,
            End,
        ] {
            session.try_send(Assistant(cmd)).unwrap();
        }
        start(&mut hu).await;
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.releases.lock().unwrap(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_can_listen_again_before_the_first_reply_packet() {
    replay("20772104", |mut hu, session, _| async move {
        for cmd in [
            Start { microphone: true },
            Reply,
            Microphone(true),
            sample(),
            End,
        ] {
            session.try_send(Assistant(cmd)).unwrap();
        }
        start(&mut hu).await;
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        start(&mut hu).await;
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        sync_input(&mut hu).await;
    })
    .await;
}

async fn vr_reply(hu: &mut DuplexStream) {
    status(hu, 1).await;
    assert_eq!(expect(hu, VR_INIT).await, proto::media_init(16_000, 1));
}

async fn vr_finish(hu: &mut DuplexStream) {
    status(hu, 0).await;
    assert!(expect(hu, VR_STOP).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn honda_wake_after_hangup_cancels_the_idle_retry_when_vr_starts() {
    replay("20772104", |mut hu, session, host| async move {
        session
            .send(HostCommand::PhoneState(PhoneState::Active))
            .await
            .unwrap();
        session
            .send(HostCommand::PhoneState(PhoneState::Idle))
            .await
            .unwrap();
        for _ in 0..3 {
            status(&mut hu, 0).await;
        }
        expect(&mut hu, VR_AUDIO_INTERRUPT).await;
        advance(Duration::from_millis(600)).await;
        send(&mut hu, TOUCH_HARD_KEY, &[8, 0x21]).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.presses.lock().unwrap(), [Command::Siri]);

        for cmd in [Start { microphone: false }, Reply, sample()] {
            session.try_send(Assistant(cmd)).unwrap();
        }
        vr_reply(&mut hu).await;
        expect(&mut hu, VR_DATA).await;
        advance(Duration::from_millis(1500)).await;
        sync_input(&mut hu).await;
        session.try_send(Assistant(Finish)).unwrap();
        status(&mut hu, 0).await;
        let idle = tokio::time::Instant::now();
        expect(&mut hu, VR_STOP).await;
        assert_eq!(idle.elapsed(), Duration::from_secs(2));
        expect(&mut hu, VR_AUDIO_INTERRUPT).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.releases.lock().unwrap(), 1);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_default_ch5_releases_capture_and_waits_for_pcm_before_reacquiring_vr() {
    replay("20772104", |mut hu, session, host| async move {
        session
            .try_send(Assistant(Start { microphone: true }))
            .unwrap();
        session.try_send(Assistant(Microphone(true))).unwrap();
        start(&mut hu).await;
        mic_block(&mut hu, &[1, 2]).await;
        assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
        session.try_send(Assistant(Reply)).unwrap();
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        mic_block(&mut hu, &[3, 4]).await;
        assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
        for timestamp_ms in [0, 20] {
            session
                .try_send(Assistant(Data {
                    timestamp_ms,
                    data: vec![55; 640],
                }))
                .unwrap();
        }
        vr_reply(&mut hu).await;
        send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 0]).await;
        for timestamp in [0, 20] {
            let chunk = frame::read_chunk(&mut hu).await.unwrap().unwrap();
            assert_eq!(chunk.channel, 5);
            let packet = frame::decode(chunk.channel, &chunk.body).unwrap();
            assert_eq!(packet.service_type, VR_DATA);
            assert_eq!(packet.timestamp_ms, Some(timestamp));
            assert_eq!(packet.body, [55; 640]);
        }
        session.try_send(Assistant(End)).unwrap();
        vr_finish(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn ch5_direct_reply_skips_mic_end_and_stops_before_capture() {
    replay("20772104", |mut hu, session, host| async move {
        for intent in [
            Start { microphone: false },
            Reply,
            Reply,
            Data {
                timestamp_ms: 0,
                data: vec![22; 640],
            },
            Microphone(true),
        ] {
            session.try_send(Assistant(intent)).unwrap();
        }
        vr_reply(&mut hu).await;
        assert_eq!(expect(&mut hu, VR_DATA).await, [22; 640]);
        vr_finish(&mut hu).await;
        start(&mut hu).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.releases.lock().unwrap(), 1);
        session.try_send(Assistant(End)).unwrap();
        session.try_send(Assistant(End)).unwrap();
        assert!(expect(&mut hu, MIC_RECORD_END).await.is_empty());
        status(&mut hu, 0).await;
        mic_block(&mut hu, &[9, 10]).await;
        assert_eq!(*host.releases.lock().unwrap(), 2);
        assert!(host.mic.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn late_identification_preserves_the_default_ch4_turn_and_voice_debounce() {
    replay_audio(false, |mut hu, session, host| async move {
        expect(&mut hu, MODULE_STATUS).await;
        send(&mut hu, TOUCH_HARD_KEY, &[8, 0x21]).await;

        sync_input(&mut hu).await;

        for cmd in [Start { microphone: false }, Reply, sample()] {
            session.try_send(Assistant(cmd)).unwrap();
        }
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(2, 1)
        );
        expect(&mut hu, NAVI_TTS_INIT).await;
        expect(&mut hu, NAVI_TTS_DATA).await;
        identify(&mut hu, "20772104").await;
        send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 1]).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.presses.lock().unwrap(), [Command::Siri]);
        session.try_send(Assistant(End)).unwrap();
        expect(&mut hu, NAVI_TTS_END).await;
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(2, 0)
        );
        for cmd in [Start { microphone: false }, Reply, sample(), End] {
            session.try_send(Assistant(cmd)).unwrap();
        }
        vr_reply(&mut hu).await;
        expect(&mut hu, VR_DATA).await;
        vr_finish(&mut hu).await;
        sync_input(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn profile_default_assistant_and_calls_stay_independent() {
    use openlife_md::{CallCommand, CallMode, HostCommand::Call};
    for channel in ["20772104", "20772105"] {
        replay_call(
            channel,
            CallMode::VrDuplex,
            |mut hu, session, host| async move {
                for cmd in [
                    Start { microphone: false },
                    Reply,
                    sample(),
                    Microphone(true),
                    End,
                ] {
                    session.try_send(Assistant(cmd)).unwrap();
                }
                if channel == "20772104" {
                    vr_reply(&mut hu).await;
                    expect(&mut hu, VR_DATA).await;
                    vr_finish(&mut hu).await;
                } else {
                    assert_eq!(
                        expect(&mut hu, MODULE_STATUS).await,
                        proto::module_status(2, 1)
                    );
                    expect(&mut hu, NAVI_TTS_INIT).await;
                    expect(&mut hu, NAVI_TTS_DATA).await;
                    expect(&mut hu, NAVI_TTS_END).await;
                    assert_eq!(
                        expect(&mut hu, MODULE_STATUS).await,
                        proto::module_status(2, 0)
                    );
                }
                start(&mut hu).await;
                expect(&mut hu, MIC_RECORD_END).await;
                status(&mut hu, 0).await;
                session
                    .try_send(Call(CallCommand::Start {
                        muted: false,
                        microphone: true,
                    }))
                    .unwrap();
                expect(&mut hu, MIC_RECOG_START).await;
                expect(&mut hu, VR_MODULE_STATUS).await;
                status(&mut hu, 1).await;
                assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(16000, 1));
                mic_block(&mut hu, &[1, 2]).await;
                assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn after_cancellation_late_reply_pcm_is_discarded_and_calls_remain_duplex() {
    use openlife_md::{CallCommand, CallMode, HostCommand::Call};
    replay_call(
        "20772104",
        CallMode::VrDuplex,
        |mut hu, session, host| async move {
            session
                .try_send(Assistant(Start { microphone: false }))
                .unwrap();
            session.try_send(Assistant(Reply)).unwrap();
            session.try_send(Assistant(sample())).unwrap();
            vr_reply(&mut hu).await;
            expect(&mut hu, VR_DATA).await;
            session.try_send(Assistant(End)).unwrap();
            session
                .try_send(Assistant(Data {
                    timestamp_ms: 20,
                    data: vec![77; 640],
                }))
                .unwrap();
            vr_finish(&mut hu).await;
            session
                .try_send(Call(CallCommand::Start {
                    muted: false,
                    microphone: true,
                }))
                .unwrap();
            expect(&mut hu, MIC_RECOG_START).await;
            expect(&mut hu, VR_MODULE_STATUS).await;
            status(&mut hu, 1).await;
            assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(16000, 1));
            session
                .try_send(Call(CallCommand::Pcm {
                    timestamp_ms: 0,
                    data: vec![1, 2],
                }))
                .unwrap();
            assert_eq!(expect(&mut hu, VR_DATA).await, [1, 2]);
            mic_block(&mut hu, &[3, 4]).await;
            assert_eq!(*host.mic.lock().unwrap(), [3, 4]);
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn changing_assistant_mode_mid_reply_only_affects_the_next_turn() {
    replay("20772104", |mut hu, session, host| async move {
        session
            .send(Assistant(Start { microphone: false }))
            .await
            .unwrap();
        session.send(Assistant(Reply)).await.unwrap();
        session.send(Assistant(sample())).await.unwrap();
        vr_reply(&mut hu).await;
        expect(&mut hu, VR_DATA).await;

        host.audio.lock().unwrap().assistant = Some(openlife_md::AssistantMode::VrFullDuplex);
        for cmd in [Microphone(true), Reply, sample(), ReplyEnded, End] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        vr_finish(&mut hu).await;
        start(&mut hu).await;
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        vr_reply(&mut hu).await;
        expect(&mut hu, VR_DATA).await;
        vr_finish(&mut hu).await;

        for cmd in [Start { microphone: true }, Reply, End] {
            session.send(Assistant(cmd)).await.unwrap();
        }
        status(&mut hu, 1).await;
        expect(&mut hu, MIC_RECOG_START).await;
        assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(16_000, 1));
        expect(&mut hu, VR_STOP).await;
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        sync_input(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn tts_reply_reopens_after_idle_and_releases_only_its_own_navi_before_capture() {
    for route in [false, true] {
        replay("20772104", |mut hu, session, host| async move {
            host.audio.lock().unwrap().assistant = Some(openlife_md::AssistantMode::TtsHalfDuplex);
            let navi = |state| proto::module_status(proto::NAVI_MODULE, state);
            if route {
                session
                    .send(HostCommand::Navigation(HostNavigation::RouteStarted(
                        RouteId(1),
                    )))
                    .await
                    .unwrap();
                assert_eq!(expect(&mut hu, MODULE_STATUS).await, navi(1));
            }
            for cmd in [Start { microphone: true }, ReplyAt { rate: 24_000 }] {
                session.send(Assistant(cmd)).await.unwrap();
            }
            start(&mut hu).await;
            expect(&mut hu, MIC_RECORD_END).await;
            status(&mut hu, 0).await;
            mic_block(&mut hu, &[1, 2]).await;
            assert!(host.mic.lock().unwrap().is_empty());
            for timestamp_ms in [0, 900] {
                session
                    .send(Assistant(Data {
                        timestamp_ms,
                        data: vec![5, 6],
                    }))
                    .await
                    .unwrap();
                if !route {
                    assert_eq!(expect(&mut hu, MODULE_STATUS).await, navi(1));
                }
                assert_eq!(
                    expect(&mut hu, NAVI_TTS_INIT).await,
                    proto::media_init(24_000, 1)
                );
                assert_eq!(expect(&mut hu, NAVI_TTS_DATA).await, [5, 6]);
                let last = tokio::time::Instant::now();
                if timestamp_ms != 0 {
                    session.send(Assistant(Microphone(true))).await.unwrap();
                }
                expect(&mut hu, NAVI_TTS_END).await;
                assert_eq!(
                    last.elapsed(),
                    Duration::from_millis(if timestamp_ms == 0 { 700 } else { 0 })
                );
                if !route {
                    assert_eq!(expect(&mut hu, MODULE_STATUS).await, navi(0));
                }
                if timestamp_ms == 0 {
                    advance(Duration::from_millis(200)).await;
                }
            }
            start(&mut hu).await;
            mic_block(&mut hu, &[3, 4]).await;
            assert_eq!(*host.mic.lock().unwrap(), [3, 4]);
            session.send(Assistant(End)).await.unwrap();
            expect(&mut hu, MIC_RECORD_END).await;
            status(&mut hu, 0).await;
            sync_input(&mut hu).await;
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn tts_reselects_the_rate_after_idle_without_interrupting_hud_guidance() {
    use openlife_md::{HostCommand::Navigation, HostNavigation::*, TurnDetail};

    replay("20772104", |mut hu, session, host| async move {
        host.audio.lock().unwrap().assistant = Some(openlife_md::AssistantMode::TtsHalfDuplex);
        let route = RouteId(1);
        let navi = |state| proto::module_status(proto::NAVI_MODULE, state);
        session.send(Navigation(RouteStarted(route))).await.unwrap();
        assert_eq!(expect(&mut hu, MODULE_STATUS).await, navi(1));
        send(&mut hu, HU_DATA_SUBSCRIBE_START, &[8, 1, 18, 2, 8, 0]).await;
        let turn = NextTurn {
            action: 1,
            next_turn: 7,
            road_name: "人民路".into(),
            total_distance: 100,
            remaining_distance: 80,
            detail: TurnDetail::TimeSeconds(5),
        };
        session
            .send(Navigation(TurnChanged(route, turn.clone())))
            .await
            .unwrap();
        assert_eq!(expect(&mut hu, MODULE_STATUS).await, navi(1));
        assert_eq!(
            NextTurn::decode_time(&expect(&mut hu, NEXT_TURN).await).unwrap(),
            turn
        );

        session
            .send(Assistant(Start { microphone: false }))
            .await
            .unwrap();
        for (command, rate, idle_ms) in [
            (ReplyAt { rate: 24_000 }, 24_000, 700),
            (ReplyAt { rate: 22_050 }, 22_050, 700),
            (Reply, 16_000, 0),
        ] {
            session.send(Assistant(command)).await.unwrap();
            session
                .send(Assistant(Data {
                    timestamp_ms: 0,
                    data: vec![5, 6],
                }))
                .await
                .unwrap();
            assert_eq!(
                expect(&mut hu, NAVI_TTS_INIT).await,
                proto::media_init(rate, 1)
            );
            assert_eq!(expect(&mut hu, NAVI_TTS_DATA).await, [5, 6]);
            let last = tokio::time::Instant::now();
            if idle_ms == 0 {
                session.send(Assistant(End)).await.unwrap();
            }
            expect(&mut hu, NAVI_TTS_END).await;
            assert_eq!(last.elapsed(), Duration::from_millis(idle_ms));
        }

        session.send(Navigation(RouteEnded(route))).await.unwrap();
        let hide = NextTurn::decode_time(&expect(&mut hu, NEXT_TURN).await).unwrap();
        assert_eq!(hide.action, 3);
        assert_eq!(expect(&mut hu, MODULE_STATUS).await, navi(0));
        sync_input(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_ch4_followup_reuses_navi_and_releases_before_listening() {
    replay("20772104", |mut hu, session, host| async move {
        host.audio.lock().unwrap().assistant = Some(openlife_md::AssistantMode::TtsHalfDuplex);
        let issue = |cmd| session.try_send(Assistant(cmd)).unwrap();
        let data = || Data {
            timestamp_ms: 0,
            data: vec![3, 4],
        };
        issue(Start { microphone: true });
        start(&mut hu).await;
        issue(ReplyAt { rate: 24000 });
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;
        issue(data());
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(proto::NAVI_MODULE, 1)
        );
        expect(&mut hu, NAVI_TTS_INIT).await;
        expect(&mut hu, NAVI_TTS_DATA).await;
        issue(Finish);
        sync_input(&mut hu).await;
        advance(Duration::from_millis(1200)).await;
        issue(Start { microphone: false });
        issue(ReplyAt { rate: 24000 });
        sync_input(&mut hu).await;
        advance(Duration::from_millis(400)).await;
        issue(data());
        expect(&mut hu, NAVI_TTS_DATA).await;
        issue(Finish);
        let now = tokio::time::Instant::now();
        issue(Start { microphone: true });
        expect(&mut hu, NAVI_TTS_END).await;
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_status(proto::NAVI_MODULE, 0)
        );
        start(&mut hu).await;
        assert_eq!(now.elapsed(), Duration::ZERO);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_vr_stop_wakes_siri_and_generic_keeps_interrupt_and_stop_disabled() {
    use openlife_md::input::{KEY_VR_START, KEY_VR_STOP};

    replay("20772104", |mut hu, _session, host| async move {
        send(&mut hu, TOUCH_HARD_KEY, &[8, KEY_VR_STOP as u8]).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.presses.lock().unwrap(), [Command::Siri]);

        // A quick VR_STOP echo after VR_START shares the 500 ms debounce window.
        advance(Duration::from_millis(500)).await;
        send(&mut hu, TOUCH_HARD_KEY, &[8, KEY_VR_START as u8]).await;
        send(&mut hu, TOUCH_HARD_KEY, &[8, KEY_VR_STOP as u8]).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.presses.lock().unwrap(), [Command::Siri; 2]);

        advance(Duration::from_millis(500)).await;
        send(&mut hu, TOUCH_HARD_KEY, &[8, KEY_VR_STOP as u8]).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.presses.lock().unwrap(), [Command::Siri; 3]);
    })
    .await;

    replay("20772105", |mut hu, session, host| async move {
        session
            .send(HostCommand::PhoneState(PhoneState::Active))
            .await
            .unwrap();
        session
            .send(HostCommand::PhoneState(PhoneState::Idle))
            .await
            .unwrap();
        for _ in 0..3 {
            status(&mut hu, 0).await;
        }
        advance(Duration::from_secs(2)).await;
        status(&mut hu, 0).await;
        send(&mut hu, TOUCH_HARD_KEY, &[8, KEY_VR_STOP as u8]).await;
        sync_input(&mut hu).await;
        assert!(host.presses.lock().unwrap().is_empty());
    })
    .await;
}

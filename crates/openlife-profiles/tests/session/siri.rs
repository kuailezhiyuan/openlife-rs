use super::*;
use openlife_md::{
    AssistantCommand::*,
    AudioCommand,
    HostCommand::{Assistant, Audio},
    InputEvent, VrStatus,
};
use tokio::time::advance;

async fn mic_block(hu: &mut DuplexStream, bytes: &[u8]) {
    send(hu, VR_MIC_DATA, bytes).await;
    sync_input(hu).await;
}

#[tokio::test(start_paused = true)]
async fn only_honda_maps_vr_start_to_the_voice_key_and_neither_opens_capture() {
    for (channel, mapped) in [("20772104", 1), ("20772105", 0)] {
        replay(channel, |mut hu, _session, host| async move {
            for state in [1, 0] {
                send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, state]).await;
            }
            sync_input(&mut hu).await;
            assert_eq!(host.presses.lock().unwrap().len(), mapped);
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
    for command in [
        Assistant(Listen),
        Audio(AudioCommand::SetVrModule(VrStatus::Running)),
    ] {
        replay("20772104", |mut hu, session, host| async move {
            let assistant = matches!(command, Assistant(_));
            session.try_send(command).unwrap();
            if assistant {
                start(&mut hu).await;
                advance(Duration::from_millis(100)).await;
                session.try_send(Assistant(End)).unwrap();
                expect(&mut hu, MIC_RECORD_END).await;
            } else {
                expect(&mut hu, VR_MODULE_STATUS).await;
                status(&mut hu, 1).await;
                advance(Duration::from_millis(100)).await;
                session
                    .try_send(Audio(AudioCommand::ReportVrModule(VrStatus::Idle)))
                    .unwrap();
            }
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
}

#[tokio::test(start_paused = true)]
async fn ordinary_voice_starts_the_echo_window_and_the_snapshot_does_not_extend_it() {
    replay_audio(false, |mut hu, _, host| async move {
        identify(&mut hu, "20772104").await;
        host.outlet.sink().voice(openlife_md::Voice::Format {
            rate: 16000,
            channels: 1,
        });
        for service in [MIC_RECOG_START, VR_MODULE_STATUS, MODULE_STATUS, VR_INIT] {
            expect(&mut hu, service).await;
        }
        let sent = tokio::time::Instant::now();
        expect(&mut hu, MODULE_STATUS).await;
        for (elapsed, count) in [(1499, 0), (1500, 1)] {
            advance(Duration::from_millis(elapsed) - sent.elapsed()).await;
            send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 1]).await;
            sync_input(&mut hu).await;
            assert_eq!(host.presses.lock().unwrap().len(), count);
        }
    })
    .await;
}

async fn status(hu: &mut DuplexStream, state: i32) {
    assert_eq!(
        expect(hu, MODULE_STATUS).await,
        proto::module_status(4, state)
    );
}

async fn start(hu: &mut DuplexStream) {
    status(hu, 1).await;
    assert!(expect(hu, MIC_RECOG_START).await.is_empty());
}

async fn reply(hu: &mut DuplexStream) {
    assert!(expect(hu, MIC_RECORD_END).await.is_empty());
    assert_eq!(expect(hu, VR_INIT).await, proto::media_init(16_000, 1));
}

async fn stop(hu: &mut DuplexStream) {
    assert!(expect(hu, VR_STOP).await.is_empty());
    status(hu, 0).await;
}

#[tokio::test(start_paused = true)]
async fn default_ch5_reply_waits_for_mic_end_and_stop_without_opening_navigation() {
    replay("20772104", |mut hu, session, host| async move {
        session.try_send(Assistant(Listen)).unwrap();
        session.try_send(Assistant(Listen)).unwrap();
        start(&mut hu).await;
        mic_block(&mut hu, &[1, 2]).await;
        assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
        session.try_send(Assistant(Reply)).unwrap();
        reply(&mut hu).await;
        // The second captured turn saw VR=0 while the reply was still playing.
        send(&mut hu, HU_MODULE_CONTROL, &[8, 4, 16, 0]).await;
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
        session.try_send(Assistant(End)).unwrap();
        for timestamp in [0, 20] {
            let chunk = frame::read_chunk(&mut hu).await.unwrap().unwrap();
            assert_eq!(chunk.channel, 5);
            let packet = frame::decode(chunk.channel, &chunk.body).unwrap();
            assert_eq!(packet.service_type, VR_DATA);
            assert_eq!(packet.timestamp_ms, Some(timestamp));
            assert_eq!(packet.body, [55; 640]);
        }
        stop(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn ch5_fast_reply_without_recorder_fences_implicit_mic_and_reopens_capture() {
    replay("20772104", |mut hu, session, host| async move {
        for intent in [
            Reply,
            Reply,
            Data {
                timestamp_ms: 0,
                data: vec![22; 640],
            },
            Listen,
        ] {
            session.try_send(Assistant(intent)).unwrap();
        }
        status(&mut hu, 1).await;
        reply(&mut hu).await;
        assert_eq!(expect(&mut hu, VR_DATA).await, [22; 640]);
        stop(&mut hu).await;
        start(&mut hu).await;
        sync_input(&mut hu).await;
        assert_eq!(*host.releases.lock().unwrap(), 0);
        session.try_send(Assistant(End)).unwrap();
        session.try_send(Assistant(End)).unwrap();
        assert!(expect(&mut hu, MIC_RECORD_END).await.is_empty());
        status(&mut hu, 0).await;
        mic_block(&mut hu, &[9, 10]).await;
        assert_eq!(*host.releases.lock().unwrap(), 1);
        assert!(host.mic.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn late_honda_identification_applies_to_the_next_assistant_turn() {
    replay_audio(false, |mut hu, session, _| async move {
        expect(&mut hu, MODULE_STATUS).await;
        session.try_send(Assistant(Listen)).unwrap();
        start(&mut hu).await;
        identify(&mut hu, "20772104").await;

        session.try_send(Assistant(Reply)).unwrap();
        reply(&mut hu).await;
        session.try_send(Assistant(Listen)).unwrap();
        expect(&mut hu, VR_STOP).await;
        expect(&mut hu, MIC_RECOG_START).await;
        session.try_send(Assistant(End)).unwrap();
        expect(&mut hu, MIC_RECORD_END).await;
        status(&mut hu, 0).await;

        session.try_send(Assistant(Reply)).unwrap();
        status(&mut hu, 1).await;
        reply(&mut hu).await;
        session.try_send(Assistant(End)).unwrap();
        stop(&mut hu).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn generic_assistant_and_raw_audio_stay_independent() {
    for channel in ["20772104", "20772105"] {
        replay(channel, |mut hu, session, host| async move {
            if channel == "20772105" {
                for intent in [Reply, Listen, Reply, End] {
                    session.try_send(Assistant(intent)).unwrap();
                }
                status(&mut hu, 1).await;
                assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(16000, 1));
                expect(&mut hu, VR_STOP).await;
                expect(&mut hu, MIC_RECOG_START).await;
                reply(&mut hu).await;
                stop(&mut hu).await;
            }
            session.try_send(Audio(AudioCommand::MicStart)).unwrap();
            session
                .try_send(Audio(AudioCommand::VrInit {
                    rate: 24000,
                    channels: 1,
                }))
                .unwrap();
            expect(&mut hu, MIC_RECOG_START).await;
            assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(24000, 1));
            mic_block(&mut hu, &[1, 2]).await;
            assert_eq!(*host.mic.lock().unwrap(), [1, 2]);
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn after_cancellation_late_reply_pcm_is_discarded_and_calls_remain_duplex() {
    use openlife_md::Voice;
    replay("20772104", |mut hu, session, host| async move {
        session.try_send(Assistant(Reply)).unwrap();
        status(&mut hu, 1).await;
        reply(&mut hu).await;
        session.try_send(Assistant(End)).unwrap();
        session
            .try_send(Assistant(Data {
                timestamp_ms: 20,
                data: vec![77; 640],
            }))
            .unwrap();
        stop(&mut hu).await;
        let sink = host.outlet.sink();
        sink.voice(Voice::Format {
            rate: 24000,
            channels: 1,
        });
        expect(&mut hu, MIC_RECOG_START).await;
        expect(&mut hu, VR_MODULE_STATUS).await;
        status(&mut hu, 1).await;
        assert_eq!(expect(&mut hu, VR_INIT).await, proto::media_init(24000, 1));
        sink.voice(Voice::Pcm {
            timestamp_ms: 0,
            data: vec![1, 2],
        });
        assert_eq!(expect(&mut hu, VR_DATA).await, [1, 2]);
        mic_block(&mut hu, &[3, 4]).await;
        assert_eq!(*host.mic.lock().unwrap(), [3, 4]);
    })
    .await;
}

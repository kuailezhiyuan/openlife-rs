use super::super::transport::{confirm_info, gated_info, Gated};
use super::*;
use std::io;
use tokio::sync::mpsc;

#[tokio::test(start_paused = true)]
async fn hu_info_alone_is_silent_and_a_greeting_without_host_needs_no_confirmation() {
    let mobile = super::super::handshake::Mobile::default();
    let ports = ports(
        quiet(),
        &mobile,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let machine = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, gates) = mpsc::channel(1);
    let peer = async {
        let mut car = Car { pipe };
        car.send(HU_INFO, &[]).await;
        car.expect_silence(Duration::from_millis(10)).await;
        assert!(!ports.report.session_up());
        car.greet(1).await;
        assert!(gates.is_empty());
        assert!(ports.report.session_up());
    };
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &machine, None, &ports),
        peer
    );
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn init_from_connected_waits_for_md_info_and_capture_follows_playback_in_fifo_order() {
    let host = Host {
        pre_submit: true,
        assistant: Some(|cmd| match cmd {
            Reply => vec![VrInit {
                rate: 16000,
                channels: 1,
            }],
            Listen => vec![MicStart],
            _ => Vec::new(),
        }),
        ..Host::default()
    };
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, mic| async move {
            car.expect_silence(Duration::from_millis(100)).await;
            let info = gated_info(&mut car, &mut gates).await;
            car.expect_silence(Duration::from_millis(50)).await;
            info.send(Ok(())).unwrap();
            car.expect(MODULE_STATUS).await;
            assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(16000, 1));
            let vr = gates.recv().await.unwrap();
            session.try_send(Assistant(Listen)).unwrap();
            car.expect_silence(Duration::from_millis(50)).await;
            vr.send(Ok(())).unwrap();
            car.expect(MIC_RECOG_START).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            mic_block(&mut car, &[3, 4]).await;
            assert_eq!(mic.next_block().await, [3, 4]);
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn both_vr_module_writes_finish_in_order_before_the_next_command() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::with_assistant(|cmd| match cmd {
        Listen => vec![SetVrModule(VrStatus::Running)],
        End => vec![VrStop],
        _ => Vec::new(),
    })
    .connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            session.try_send(Assistant(Listen)).unwrap();
            session.try_send(Assistant(End)).unwrap();
            let body = proto::module_status(proto::VR_MODULE, proto::VR_RUNNING);
            assert_eq!(car.expect(VR_MODULE_STATUS).await.body, body);
            let vr = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(400)).await;
            vr.send(Ok(())).unwrap();
            assert_eq!(car.expect(MODULE_STATUS).await.body, body);
            let cmd = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(150)).await;
            cmd.send(Ok(())).unwrap();
            car.expect(VR_STOP).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn navigation_module_write_must_complete_before_a_queued_audio_command() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::with_assistant(|cmd| match cmd {
        Listen => vec![MicStart],
        _ => Vec::new(),
    })
    .connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            session
                .try_send(HostCommand::Navigation(HostNavigation::RouteStarted(
                    RouteId(1),
                )))
                .unwrap();
            session.try_send(Assistant(Listen)).unwrap();
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
            );
            let module = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(50)).await;
            module.send(Ok(())).unwrap();
            car.expect(MIC_RECOG_START).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn failure_of_md_info_or_either_module_frame_retires_the_queue() {
    for failed in [MD_INFO, VR_MODULE_STATUS, MODULE_STATUS] {
        let host = Host {
            pre_submit: failed == MD_INFO,
            assistant: Some(|cmd| match cmd {
                Listen => vec![SetVrModule(VrStatus::Running)],
                Reply => vec![VrInit {
                    rate: 16000,
                    channels: 1,
                }],
                End => vec![VrStop],
                _ => Vec::new(),
            }),
            ..Host::default()
        };
        let (tx, mut gates) = mpsc::channel(1);
        let result = host
            .connect_with(
                65536,
                |pipe| Gated(pipe, tx),
                |mut car, session, _| async move {
                    let mut gate = gated_info(&mut car, &mut gates).await;
                    session.try_send(Assistant(Listen)).unwrap();
                    session.try_send(Assistant(End)).unwrap();
                    if failed != MD_INFO {
                        gate.send(Ok(())).unwrap();
                        car.expect(MODULE_STATUS).await;
                        car.expect(VR_MODULE_STATUS).await;
                        gate = gates.recv().await.unwrap();
                        if failed == MODULE_STATUS {
                            gate.send(Ok(())).unwrap();
                            car.expect(MODULE_STATUS).await;
                            gate = gates.recv().await.unwrap();
                        }
                    }
                    gate.send(Err(io::Error::new(ErrorKind::BrokenPipe, "socket failed")))
                        .unwrap();
                    session.closed().await;
                    assert!(frame::read_chunk(&mut car.pipe).await.unwrap().is_none());
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err().root_cause().to_string(),
            "socket failed"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn pending_vr_writes_keep_input_heartbeat_prompt_and_disconnect_live() {
    let host = Host::with_assistant(|cmd| match cmd {
        Reply => vec![VrInit {
            rate: 16000,
            channels: 1,
        }],
        End => vec![VrStop],
        _ => Vec::new(),
    });
    let sink = host.outlet.sink();
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            car.start_the_encoder().await;
            session.try_send(Assistant(Reply)).unwrap();
            car.expect(VR_INIT).await;
            let init = gates.recv().await.unwrap();
            session.try_send(Assistant(End)).unwrap();

            car.send(HU_GO_TO_FOREGROUND, &[]).await;
            car.expect(GO_TO_FOREGROUND_RESPONSE).await;
            let start = Instant::now();
            sink.navi(Navi::Pcm {
                timestamp_ms: 7,
                data: vec![1, 2],
            });
            car.expect(NAVI_TTS_INIT).await;
            assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [1, 2]);
            car.expect(NAVI_TTS_END).await;
            assert_eq!(start.elapsed(), Duration::from_millis(700));
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(VIDEO_HEARTBEAT).await;

            init.send(Ok(())).unwrap();
            car.expect(VR_STOP).await;
            let stop = gates.recv().await.unwrap();
            drop(car);
            session.closed().await;
            assert!(stop.is_closed());
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn initial_snapshot_follows_vr_status_already_queued_on_the_command_lane() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::with_assistant(|cmd| match cmd {
        Listen => vec![SetVrModule(VrStatus::Running)],
        _ => Vec::new(),
    })
    .connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            gated_info(&mut car, &mut gates).await.send(Ok(())).unwrap();
            session.try_send(Assistant(Listen)).unwrap();
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 0), (6, 0)])
            );
            car.expect(VR_MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn pending_greeting_keeps_eof_live_and_never_releases_queued_audio() {
    let (tx, mut gates) = mpsc::channel(1);
    Host {
        pre_submit: true,
        ..Host::default()
    }
    .connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            car.send(HU_PROTOCOL_VERSION, &[8, 1, 16, 0]).await;
            car.send(HU_INFO, &[]).await;
            car.expect_silence(Duration::from_millis(600)).await;
            drop(car);
            session.closed().await;
            assert!(info.is_closed());
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn assistant_batch_waits_for_each_write_before_switching_channels_or_reopening() {
    use crate::{AssistantCommand, AudioCommand, HostCommand::Assistant};
    struct Speech;
    impl SessionBehavior for Speech {
        fn assistant(&mut self, command: AssistantCommand) -> Vec<AudioCommand> {
            match command {
                AssistantCommand::Listen => vec![MicStart],
                AssistantCommand::Reply => vec![
                    MicEnd,
                    VrInit {
                        rate: 16000,
                        channels: 1,
                    },
                ],
                AssistantCommand::End => vec![VrStop, ReportVrModule(VrStatus::Idle)],
                _ => panic!("unexpected intent {command:?}"),
            }
        }
    }
    let host = Watched {
        behavior: Some(Box::new(|| Box::new(Speech))),
        ..Default::default()
    };
    let ports = ports(
        quiet(),
        &host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, mut gates) = mpsc::channel(1);
    let peer = async {
        let mut car = Car { pipe };
        let info = gated_info(&mut car, &mut gates).await;
        let session = host.handle();
        session
            .try_send(Assistant(AssistantCommand::Reply))
            .unwrap();
        session.try_send(Assistant(AssistantCommand::End)).unwrap();
        session
            .try_send(Assistant(AssistantCommand::Listen))
            .unwrap();
        confirm_info(&mut car, info).await;
        for service in [
            MIC_RECORD_END,
            VR_INIT,
            VR_STOP,
            MODULE_STATUS,
            MIC_RECOG_START,
        ] {
            car.expect(service).await;
            let gate = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(25)).await;
            gate.send(Ok(())).unwrap();
        }
    };
    let machine = Machine::default();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            run_transport(Gated(device, tx), &machine, None, &ports),
            peer
        )
    })
    .await
    .unwrap();
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn standalone_idle_report_releases_voice_once_after_the_write() {
    let host = &Host::with_assistant(|cmd| match cmd {
        Listen => vec![ReportVrModule(VrStatus::Idle)],
        End => vec![VrStop],
        _ => Vec::new(),
    });
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            assert_eq!(*host.releases.lock().unwrap(), 0);
            session.try_send(Assistant(Listen)).unwrap();
            session.try_send(Assistant(End)).unwrap();
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
            );
            let idle = gates.recv().await.unwrap();
            assert_eq!(*host.releases.lock().unwrap(), 0);
            idle.send(Ok(())).unwrap();
            car.expect(VR_STOP).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.ask(&[0]).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
        },
    )
    .await
    .unwrap();
    assert_eq!(*host.releases.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn empty_assistant_end_resumes_outlet_voice() {
    use crate::{AssistantCommand, AudioCommand, HostCommand::Assistant};
    struct Speech;
    impl SessionBehavior for Speech {
        fn assistant(&mut self, command: AssistantCommand) -> Vec<AudioCommand> {
            match command {
                AssistantCommand::Listen => vec![MicStart],
                AssistantCommand::Reply => vec![MicEnd],
                AssistantCommand::End => vec![],
                _ => panic!("unexpected intent {command:?}"),
            }
        }
    }
    let host = Watched {
        behavior: Some(Box::new(|| Box::new(Speech))),
        ..Default::default()
    };
    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();
    let ports = ports(
        outlet,
        &host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let (device, pipe) = tokio::io::duplex(65536);
    let peer = async {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        let session = host.handle();
        session
            .try_send(Assistant(AssistantCommand::Listen))
            .unwrap();
        car.expect(MIC_RECOG_START).await;
        session
            .try_send(Assistant(AssistantCommand::Reply))
            .unwrap();
        car.expect(MIC_RECORD_END).await;
        sink.voice(Voice::Format {
            rate: 16000,
            channels: 1,
        });
        sink.voice(Voice::Pcm {
            timestamp_ms: 123,
            data: vec![1, 2],
        });
        car.expect_silence(Duration::from_millis(10)).await;
        session.try_send(Assistant(AssistantCommand::End)).unwrap();
        for service in [MIC_RECOG_START, VR_MODULE_STATUS, MODULE_STATUS, VR_INIT] {
            car.expect(service).await;
        }
        let pcm = car.expect(VR_DATA).await;
        assert_eq!(pcm.timestamp_ms, Some(123));
        assert_eq!(pcm.body, [1, 2]);
    };
    let machine = Machine::default();
    let (result, ()) = tokio::join!(run(device, &machine, None, &ports), peer);
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn state_tracks_confirmed_capture_and_prompt_end_without_releasing_voice_early() {
    use crate::{AssistantCommand::*, HostCommand::Assistant, SessionState};
    let host = &Host::default();
    let (tx, mut gates) = mpsc::channel(1);
    let sink = host.outlet.sink();
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            car.start_the_encoder().await;
            car.start_the_encoder().await;
            let video = SessionState {
                video_active: true,
                ..Default::default()
            };
            assert_eq!(*host.states.lock().unwrap(), [video]);
            session.try_send(Assistant(Listen)).unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MIC_RECOG_START).await;
            let mic = gates.recv().await.unwrap();
            assert_eq!(*host.states.lock().unwrap(), [video]);
            mic.send(Ok(())).unwrap();
            car.ask(&[0]).await;
            let listening = SessionState {
                microphone_active: true,
                ..video
            };
            sink.navi(Navi::Pcm {
                timestamp_ms: 0,
                data: vec![0, 1],
            });
            sink.navi(Navi::Ended);
            car.expect(NAVI_TTS_INIT).await;
            car.expect(NAVI_TTS_DATA).await;
            car.expect(NAVI_TTS_END).await;
            let prompt = gates.recv().await.unwrap();
            let speaking = SessionState {
                prompt_active: true,
                ..listening
            };
            assert_eq!(*host.states.lock().unwrap(), [video, listening, speaking]);
            prompt.send(Ok(())).unwrap();
            session.try_send(Assistant(End)).unwrap();
            car.expect(MIC_RECORD_END).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MODULE_STATUS).await;
            let idle = gates.recv().await.unwrap();
            assert_eq!(*host.releases.lock().unwrap(), 0);
            assert_eq!(
                *host.states.lock().unwrap(),
                [video, listening, speaking, listening, video]
            );
            idle.send(Ok(())).unwrap();
            car.send(HU_VIDEO_ENCODER_PAUSE, &[]).await;
            car.ask(&[0]).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
            assert_eq!(
                host.states.lock().unwrap().last(),
                Some(&SessionState::default())
            );
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_call_idle_write_never_releases_voice() {
    let host = &Host::default();
    let (tx, mut gates) = mpsc::channel(1);
    let sink = host.outlet.sink();
    let result = host
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                sink.voice(Voice::Format {
                    rate: 16000,
                    channels: 1,
                });
                sink.voice(Voice::Ended);
                for service in [
                    MIC_RECOG_START,
                    VR_MODULE_STATUS,
                    MODULE_STATUS,
                    VR_INIT,
                    VR_STOP,
                    MIC_RECORD_END,
                    VR_MODULE_STATUS,
                ] {
                    car.expect(service).await;
                    gates.recv().await.unwrap().send(Ok(())).unwrap();
                }
                car.expect(MODULE_STATUS).await;
                gates
                    .recv()
                    .await
                    .unwrap()
                    .send(Err(io::Error::other("idle failed")))
                    .unwrap();
                session.closed().await;
            },
        )
        .await;
    assert!(format!("{:#}", result.unwrap_err()).contains("idle failed"));
    assert_eq!(*host.releases.lock().unwrap(), 0);
    assert_eq!(
        host.states
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.microphone_active)
            .collect::<Vec<_>>(),
        [true, false]
    );
}

#[tokio::test(start_paused = true)]
async fn music_without_a_control_handle_needs_no_confirmed_stop() {
    let mobile = super::super::handshake::Mobile::default();
    let ports = ports(
        Arc::new(Outlet::new()),
        &mobile,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    let settings = Machine::default();
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, gates) = mpsc::channel(1);
    let peer = async {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        let sink = ports.outlet.sink();
        sink.media(Media::Format {
            rate: 48000,
            channels: 2,
        });
        sink.media(Media::Ended);
        for id in [
            MEDIA_INIT,
            MEDIA_STOP,
            MEDIA_INIT,
            MODULE_STATUS,
            MODULE_STATUS,
            MEDIA_STOP,
        ] {
            car.expect(id).await;
        }
        assert!(gates.is_empty());
        mic_block(&mut car, &[1, 2]).await;
    };
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &settings, None, &ports),
        peer
    );
    result.unwrap();
}

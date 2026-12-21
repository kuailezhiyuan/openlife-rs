use super::super::transport::{confirm_info, gated_info, Gated};
use super::*;
use crate::{CallCommand, HostCommand::Call};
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
        ..Host::with_assistant_mode(AssistantMode::VrHalfDuplex)
    };
    let (tx, mut gates) = mpsc::channel(1);
    let host = &host;
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, mic| async move {
            car.expect_silence(Duration::from_millis(100)).await;
            let info = gated_info(&mut car, &mut gates).await;
            car.expect_silence(Duration::from_millis(50)).await;
            confirm_info(&mut car, info).await;
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            assert_eq!(car.expect(VR_INIT).await.body, proto::media_init(16000, 1));
            let vr = gates.recv().await.unwrap();
            session.try_send(Assistant(Microphone(true))).unwrap();
            car.expect_silence(Duration::from_millis(50)).await;
            vr.send(Ok(())).unwrap();
            car.expect(VR_DATA).await;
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
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
            );
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(VR_STOP).await;
            assert_eq!(*host.releases.lock().unwrap(), 0);
            assert!(
                host.turns
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .unwrap()
                    .reply_active
            );
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MIC_RECOG_START).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, proto::VR_RUNNING)
            );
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
    Host::with_call_mode(CallMode::VrDuplex)
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                session
                    .try_send(Call(CallCommand::Start {
                        muted: false,
                        microphone: false,
                    }))
                    .unwrap();
                session.try_send(Call(CallCommand::End)).unwrap();
                let body = proto::module_status(proto::VR_MODULE, proto::VR_RUNNING);
                assert_eq!(car.expect(VR_MODULE_STATUS).await.body, body);
                let vr = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(400)).await;
                vr.send(Ok(())).unwrap();
                assert_eq!(car.expect(MODULE_STATUS).await.body, body);
                let cmd = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(150)).await;
                cmd.send(Ok(())).unwrap();
                for service in [VR_INIT, VR_STOP, VR_MODULE_STATUS, MODULE_STATUS] {
                    car.expect(service).await;
                    gates.recv().await.unwrap().send(Ok(())).unwrap();
                }
            },
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn navigation_module_write_must_complete_before_a_queued_audio_command() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::default()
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
                session.try_send(HostCommand::Microphone(true)).unwrap();
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_status(proto::NAVI_MODULE, proto::NAVI_RUNNING)
                );
                let module = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(50)).await;
                module.send(Ok(())).unwrap();
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_status(proto::VR_MODULE, proto::VR_RUNNING)
                );
                gates.recv().await.unwrap().send(Ok(())).unwrap();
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
            ..Host::with_call_mode(CallMode::VrDuplex)
        };
        let (tx, mut gates) = mpsc::channel(1);
        let result = host
            .connect_with(
                65536,
                |pipe| Gated(pipe, tx),
                |mut car, session, _| async move {
                    let mut gate = gated_info(&mut car, &mut gates).await;
                    session
                        .try_send(Call(CallCommand::Start {
                            muted: false,
                            microphone: false,
                        }))
                        .unwrap();
                    session.try_send(Call(CallCommand::End)).unwrap();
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
async fn pending_vr_writes_keep_input_heartbeat_and_disconnect_live() {
    let host = Host::with_assistant_mode(AssistantMode::VrHalfDuplex);
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            car.start_the_encoder().await;
            session
                .try_send(Assistant(Start { microphone: false }))
                .unwrap();
            session.try_send(Assistant(Reply)).unwrap();
            session.try_send(Assistant(pcm())).unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(VR_INIT).await;
            let init = gates.recv().await.unwrap();
            session.try_send(Assistant(End)).unwrap();

            car.send(HU_GO_TO_FOREGROUND, &[]).await;
            car.expect(GO_TO_FOREGROUND_RESPONSE).await;
            car.expect(VIDEO_HEARTBEAT).await;

            init.send(Ok(())).unwrap();
            car.expect(VR_DATA).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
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
async fn initial_snapshot_precedes_queued_vr_status_on_the_command_lane() {
    let (tx, mut gates) = mpsc::channel(1);
    Host::with_call_mode(CallMode::VrDuplex)
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                gated_info(&mut car, &mut gates).await.send(Ok(())).unwrap();
                session
                    .try_send(Call(CallCommand::Start {
                        muted: false,
                        microphone: false,
                    }))
                    .unwrap();
                assert_eq!(
                    car.expect(MODULE_STATUS).await.body,
                    proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 0), (6, 0)])
                );
                car.expect(VR_MODULE_STATUS).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                car.expect(MODULE_STATUS).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                car.expect(VR_INIT).await;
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
    let host = Host::with_assistant_mode(AssistantMode::VrHalfDuplex);
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            for command in [
                Start { microphone: false },
                Reply,
                pcm(),
                Microphone(true),
                End,
                Start { microphone: true },
            ] {
                session.try_send(Assistant(command)).unwrap();
            }
            confirm_info(&mut car, info).await;
            for service in [
                MODULE_STATUS,
                VR_INIT,
                VR_DATA,
                MODULE_STATUS,
                VR_STOP,
                MIC_RECOG_START,
                MODULE_STATUS,
                MIC_RECORD_END,
                MODULE_STATUS,
                MIC_RECOG_START,
                MODULE_STATUS,
            ] {
                car.expect(service).await;
                let gate = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(25)).await;
                gate.send(Ok(())).unwrap();
            }
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn standalone_idle_report_releases_voice_once_after_the_write() {
    let host = &Host::default();
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for active in [true, false, false] {
                session.try_send(HostCommand::Microphone(active)).unwrap();
            }
            car.expect(MODULE_STATUS).await;
            let running = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(1600)).await;
            assert!(host.vr_reports.lock().unwrap().is_empty());
            let confirmed = Instant::now().into_std();
            running.send(Ok(())).unwrap();
            for service in [MIC_RECOG_START, MIC_RECORD_END] {
                car.expect(service).await;
                assert_eq!(*host.vr_reports.lock().unwrap(), [confirmed]);
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            }
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
            );
            let idle = gates.recv().await.unwrap();
            assert_eq!(*host.releases.lock().unwrap(), 0);
            idle.send(Ok(())).unwrap();
            car.ask(&[0]).await;
            assert_eq!(*host.releases.lock().unwrap(), 1);
            car.expect_silence(Duration::from_millis(10)).await;
        },
    )
    .await
    .unwrap();
    assert_eq!(*host.releases.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn ending_an_empty_turn_allows_standalone_recording() {
    let host = &Host::default();
    host.connect(65536, |mut car, session, mic| async move {
        car.introduce("20062100").await;
        for command in [
            Assistant(Start { microphone: false }),
            Assistant(End),
            HostCommand::Microphone(true),
        ] {
            session.try_send(command).unwrap();
        }
        car.expect(MODULE_STATUS).await;
        car.expect(MIC_RECOG_START).await;
        mic_block(&mut car, &[1, 2]).await;
        assert_eq!(mic.next_block().await, [1, 2]);
        assert_eq!(host.turns.lock().unwrap().last(), Some(&None));
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn navigation_and_standalone_capture_share_writes_without_interrupting_each_other() {
    let host = &Host::default();
    let sink = host.outlet.sink();
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, mic| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            let prompt = |n| {
                sink.navi(Navi::Pcm {
                    timestamp_ms: n,
                    data: vec![n as u8, 0],
                })
            };
            prompt(1);
            car.expect(NAVI_TTS_INIT).await;
            let init = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(10)).await;
            init.send(Ok(())).unwrap();
            assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [1, 0]);
            let first = gates.recv().await.unwrap();
            session.try_send(HostCommand::Microphone(true)).unwrap();
            car.ask(&[0]).await;
            car.expect_silence(Duration::from_millis(800)).await;
            first.send(Ok(())).unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MIC_RECOG_START).await;
            let start = gates.recv().await.unwrap();
            prompt(2);
            car.expect_silence(Duration::from_millis(10)).await;
            start.send(Ok(())).unwrap();
            assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [2, 0]);
            let second = gates.recv().await.unwrap();
            mic_block(&mut car, &[3, 4]).await;
            assert_eq!(mic.next_block().await, [3, 4]);
            session.try_send(HostCommand::Microphone(false)).unwrap();
            car.expect_silence(Duration::from_millis(10)).await;
            second.send(Ok(())).unwrap();
            for service in [MIC_RECORD_END, MODULE_STATUS] {
                car.expect(service).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            }
            prompt(3);
            assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [3, 0]);
            let last = gates.recv().await.unwrap();
            car.expect_silence(Duration::from_millis(800)).await;
            let confirmed = Instant::now();
            last.send(Ok(())).unwrap();
            car.expect(NAVI_TTS_END).await;
            assert_eq!(confirmed.elapsed(), Duration::from_millis(1500));
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            assert_eq!(*host.releases.lock().unwrap(), 1);
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_navigation_write_stops_the_prompt_and_queued_capture() {
    for failed in [NAVI_TTS_INIT, NAVI_TTS_DATA, NAVI_TTS_END] {
        let host = Host::default();
        let sink = host.outlet.sink();
        let (tx, mut gates) = mpsc::channel(1);
        let result = host
            .connect_with(
                65536,
                |pipe| Gated(pipe, tx),
                |mut car, session, _| async move {
                    let info = gated_info(&mut car, &mut gates).await;
                    confirm_info(&mut car, info).await;
                    sink.navi(Navi::Pcm {
                        timestamp_ms: 0,
                        data: vec![1, 2],
                    });
                    sink.navi(Navi::Ended);
                    for service in [NAVI_TTS_INIT, NAVI_TTS_DATA, NAVI_TTS_END] {
                        car.expect(service).await;
                        let gate = gates.recv().await.unwrap();
                        if service == failed {
                            session.try_send(HostCommand::Microphone(true)).unwrap();
                            car.expect_silence(Duration::from_millis(10)).await;
                            gate.send(Err(io::Error::other("navigation write failed")))
                                .unwrap();
                            session.closed().await;
                            assert!(frame::read_chunk(&mut car.pipe).await.unwrap().is_none());
                            break;
                        }
                        gate.send(Ok(())).unwrap();
                    }
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err().root_cause().to_string(),
            "navigation write failed"
        );
        assert_eq!(*host.releases.lock().unwrap(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn state_tracks_confirmed_capture_and_prompt_end_without_releasing_voice_early() {
    use crate::SessionState;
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
            session.try_send(HostCommand::Microphone(true)).unwrap();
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
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(NAVI_TTS_DATA).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(VIDEO_HEARTBEAT).await;
            car.expect(NAVI_TTS_END).await;
            let prompt = gates.recv().await.unwrap();
            let speaking = SessionState {
                prompt_active: true,
                ..listening
            };
            assert_eq!(*host.states.lock().unwrap(), [video, listening, speaking]);
            prompt.send(Ok(())).unwrap();
            session.try_send(HostCommand::Microphone(false)).unwrap();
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
    let host = &Host::with_call_mode(CallMode::VrDuplex);
    let (tx, mut gates) = mpsc::channel(1);
    let result = host
        .connect_with(
            65536,
            |pipe| Gated(pipe, tx),
            |mut car, session, _| async move {
                let info = gated_info(&mut car, &mut gates).await;
                confirm_info(&mut car, info).await;
                session
                    .try_send(Call(CallCommand::Start {
                        muted: false,
                        microphone: true,
                    }))
                    .unwrap();
                session.try_send(Call(CallCommand::End)).unwrap();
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

#[tokio::test(start_paused = true)]
async fn queued_finish_separates_old_and_new_navigation_during_module_write() {
    let host = Host::with_assistant_mode(AssistantMode::TtsHalfDuplex);
    let sink = host.outlet.sink();
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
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
            car.expect(MODULE_STATUS).await;
            let module = gates.recv().await.unwrap();
            let nav = |sample| {
                sink.navi(Navi::Format {
                    rate: 16000,
                    channels: 1,
                });
                sink.navi(Navi::Pcm {
                    timestamp_ms: 0,
                    data: vec![sample; 2],
                });
                sink.navi(Navi::Ended);
            };
            nav(1);
            for cmd in [
                Start { microphone: false },
                End,
                Start { microphone: false },
                Reply,
                Data {
                    timestamp_ms: 0,
                    data: vec![2; 2],
                },
                Finish,
            ] {
                session.try_send(Assistant(cmd)).unwrap();
            }
            nav(3);
            session.try_send(Assistant(Finish)).unwrap();
            car.expect_silence(Duration::from_millis(20)).await;
            module.send(Ok(())).unwrap();
            for sample in [2, 3] {
                car.expect(NAVI_TTS_INIT).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                assert_eq!(car.expect(NAVI_TTS_DATA).await.body, [sample; 2]);
                gates.recv().await.unwrap().send(Ok(())).unwrap();
                car.expect(NAVI_TTS_END).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            }
            car.expect_silence(Duration::from_millis(20)).await;
        },
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn resuming_capture_during_finish_waits_for_stop_without_closing_the_turn() {
    let host = &Host::with_assistant_mode(AssistantMode::VrHalfDuplex);
    let (tx, mut gates) = mpsc::channel(1);
    host.connect_with(
        65536,
        |pipe| Gated(pipe, tx),
        |mut car, session, _| async move {
            let info = gated_info(&mut car, &mut gates).await;
            confirm_info(&mut car, info).await;
            for command in [
                Start { microphone: false },
                Reply,
                pcm(),
                Finish,
                Start { microphone: true },
            ] {
                session.try_send(Assistant(command)).unwrap();
            }
            for id in [MODULE_STATUS, VR_INIT, VR_DATA] {
                car.expect(id).await;
                gates.recv().await.unwrap().send(Ok(())).unwrap();
            }
            assert_eq!(
                car.expect(MODULE_STATUS).await.body,
                proto::module_status(4, 0)
            );
            for id in [VR_STOP, MIC_RECOG_START] {
                let write = gates.recv().await.unwrap();
                car.expect_silence(Duration::from_millis(10)).await;
                assert_eq!(*host.releases.lock().unwrap(), 0);
                assert!(!host.turns.lock().unwrap().contains(&None));
                write.send(Ok(())).unwrap();
                car.expect(id).await;
            }
            assert_eq!(*host.releases.lock().unwrap(), 1);
            assert!(!host.turns.lock().unwrap().contains(&None));
            gates.recv().await.unwrap().send(Ok(())).unwrap();
            car.expect(MODULE_STATUS).await;
            gates.recv().await.unwrap().send(Ok(())).unwrap();
        },
    )
    .await
    .unwrap();
}

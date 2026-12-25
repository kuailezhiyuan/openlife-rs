use super::*;
use openlife_md::{Media, Navi, NowPlaying, Position, Track};

async fn mode(hu: &mut DuplexStream, value: i32) {
    let body = wire::FeatureConfigList {
        count: 1,
        entries: vec![wire::FeatureConfig {
            key: Some("AUDIO_TRANSMISSION_MODE".into()),
            value: Some(value),
        }],
        ..Default::default()
    }
    .encode_to_vec();
    send(hu, HU_FEATURE_CONFIG_RESPONSE, &body).await;
}

fn format() -> Media {
    Media::Format {
        rate: 44100,
        channels: 2,
    }
}

async fn expect_start(hu: &mut DuplexStream) {
    for service in [MEDIA_INIT, MEDIA_STOP, MEDIA_INIT] {
        expect(hu, service).await;
    }
    for state in [0, 1] {
        assert_eq!(
            expect(hu, MODULE_STATUS).await,
            proto::module_status(3, state)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_selected_unit_drops_music_pcm_older_than_300_ms() {
    for (channel, age_ms, keep) in [
        ("20772104", 300, true),
        ("20772105", 301, true),
        ("20772104", 301, false),
    ] {
        replay(channel, |mut hu, _, host| async move {
            let sink = host.outlet.sink();
            sink.media(format());
            sink.media(Media::Pcm {
                timestamp_ms: 20,
                data: vec![7, 8],
            });
            sink.media(Media::Ended);
            // replay joins both futures in one task. advance moves the clock before yielding.
            tokio::time::advance(Duration::from_millis(age_ms)).await;
            expect_start(&mut hu).await;
            if keep {
                assert_eq!(expect(&mut hu, MEDIA_DATA).await, [7, 8]);
            }
            expect(&mut hu, MEDIA_STOP).await;
        })
        .await;
    }
}

async fn expect_bluetooth(hu: &mut DuplexStream, host: &AudioHost) {
    for state in [0, 1, 1] {
        send(hu, HU_MODULE_CONTROL, &[8, 3, 16, state]).await;
        assert_eq!(expect(hu, MODULE_STATUS).await, proto::module_status(3, 0));
    }
    assert!(host.presses.lock().unwrap().is_empty());
    assert_eq!(
        *host.events.lock().unwrap(),
        [0, 1, 1].map(|state| Event::ModuleControl(proto::ModuleControl { module: 3, state }))
    );
    for key in [0x1f, 0x20] {
        send(hu, TOUCH_HARD_KEY, &[8, key]).await;
    }
    sync_input(hu).await;
    assert_eq!(
        *host.presses.lock().unwrap(),
        [Command::Play, Command::Pause]
    );

    let sink = host.outlet.sink();
    for playing in [true, false, true] {
        sink.playing(NowPlaying::Position(Position {
            elapsed_ms: 1000,
            playing: Some(playing),
        }));
    }
    sink.playing(NowPlaying::Track(Track {
        song: Some("Song".into()),
        ..Default::default()
    }));
    sink.playing(NowPlaying::Artwork(vec![1, 2, 3]));
    for _ in 0..2 {
        expect(hu, MEDIA_INFO).await;
    }
    host.report
        .with(|r| assert_eq!(r.now_playing.playing, Some(true)));
    assert_eq!(*host.report.artwork().unwrap().bytes, [1, 2, 3]);
    sink.media(format());
    sink.media(Media::Pcm {
        timestamp_ms: 20,
        data: vec![7, 8],
    });
    sink.media(Media::Ended);
    // The next timer fires only once the queued audio has drained.
    expect(hu, MEDIA_PROGRESS_BAR).await;
}

#[tokio::test(start_paused = true)]
async fn bluetooth_from_host_or_early_features_keeps_keys_metadata_and_speech() {
    use openlife_md::{CallCommand, CallMode};
    for bluetooth in [true, false] {
        replay_host(
            bluetooth,
            Some(CallMode::VrDuplex),
            |mut hu, session, host| async move {
                if !bluetooth {
                    mode(&mut hu, 1).await;
                }
                identify(&mut hu, "20772104").await;
                mode(&mut hu, 0).await;
                send(&mut hu, HU_FEATURE_CONFIG_RESPONSE, &[]).await;
                identify(&mut hu, "20772104").await;
                host.outlet.sink().media(format());
                assert_eq!(
                    expect(&mut hu, MODULE_STATUS).await,
                    proto::module_statuses(&[
                        (1, 0),
                        (2, 0),
                        (3, 0),
                        (4, 0),
                        (6, 0),
                        (8, 0),
                        (9, 0)
                    ])
                );
                expect_bluetooth(&mut hu, &host).await;

                let sink = host.outlet.sink();
                sink.navi(Navi::Pcm {
                    timestamp_ms: 0,
                    data: vec![1, 2],
                });
                assert_eq!(
                    expect(&mut hu, MODULE_STATUS).await,
                    proto::module_status(2, 1)
                );
                expect(&mut hu, NAVI_TTS_INIT).await;
                assert_eq!(expect(&mut hu, NAVI_TTS_DATA).await, [1, 2]);
                session
                    .send(HostCommand::Call(CallCommand::Start {
                        muted: false,
                        microphone: true,
                    }))
                    .await
                    .unwrap();
                session
                    .send(HostCommand::Call(CallCommand::Pcm {
                        timestamp_ms: 0,
                        data: vec![3, 4],
                    }))
                    .await
                    .unwrap();
                for service in [
                    NAVI_TTS_END,
                    MODULE_STATUS,
                    MIC_RECOG_START,
                    VR_MODULE_STATUS,
                    MODULE_STATUS,
                    VR_INIT,
                ] {
                    expect(&mut hu, service).await;
                }
                assert_eq!(expect(&mut hu, VR_DATA).await, [3, 4]);
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn late_bluetooth_overrides_an_open_stream_before_the_snapshot_and_resume() {
    replay_audio(false, |mut hu, _, host| async move {
        identify(&mut hu, "20772104").await;
        host.outlet.sink().media(format());
        expect_start(&mut hu).await;
        for value in [1, 1, 0] {
            mode(&mut hu, value).await;
        }
        assert_eq!(
            expect(&mut hu, MODULE_STATUS).await,
            proto::module_statuses(&[(1, 0), (2, 0), (3, 0), (4, 0), (6, 0), (8, 0), (9, 0)])
        );
        expect_bluetooth(&mut hu, &host).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn usb_and_other_units_keep_standard_music_and_repeated_controls() {
    for (channel, bluetooth) in [("20772104", false), ("20772105", true)] {
        replay_audio(bluetooth, |mut hu, _, host| async move {
            mode(&mut hu, i32::from(bluetooth)).await;
            identify(&mut hu, channel).await;
            expect(&mut hu, MODULE_STATUS).await;
            for state in [0, 1, 1] {
                send(&mut hu, HU_MODULE_CONTROL, &[8, 3, 16, state]).await;
            }
            sync_input(&mut hu).await;
            assert_eq!(
                *host.presses.lock().unwrap(),
                [Command::Pause, Command::Play, Command::Play]
            );
            let sink = host.outlet.sink();
            sink.media(format());
            expect_start(&mut hu).await;
            sink.media(Media::Pcm {
                timestamp_ms: 20,
                data: vec![7, 8],
            });
            assert_eq!(expect(&mut hu, MEDIA_DATA).await, [7, 8]);
            for playing in [true, false, true] {
                sink.playing(NowPlaying::Position(Position {
                    elapsed_ms: 1000,
                    playing: Some(playing),
                }));
            }
            expect(&mut hu, MEDIA_PAUSE).await;
            expect(&mut hu, MEDIA_RESUME_PLAY).await;
            expect_start(&mut hu).await;
            sink.media(Media::Ended);
            expect(&mut hu, MEDIA_STOP).await;
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn late_bluetooth_cannot_erase_the_player_a_call_must_stop() {
    use openlife_md::{CallCommand, CallMode};
    replay_call(
        "20772104",
        CallMode::MediaMic,
        |mut hu, session, host| async move {
            let sink = host.outlet.sink();
            sink.media(format());
            expect_start(&mut hu).await;
            mode(&mut hu, 1).await;
            sync_input(&mut hu).await;
            sink.media(Media::Pcm {
                timestamp_ms: 10,
                data: vec![1, 2, 3, 4],
            });
            tokio::time::sleep(Duration::from_millis(10)).await;
            session
                .send(HostCommand::Call(CallCommand::Start {
                    muted: false,
                    microphone: false,
                }))
                .await
                .unwrap();
            expect(&mut hu, MEDIA_STOP).await;
            assert_eq!(
                expect(&mut hu, MODULE_STATUS).await,
                proto::module_status(proto::VR_MODULE, 1)
            );
            assert_eq!(
                expect(&mut hu, MEDIA_INIT).await,
                proto::media_init(48_000, 2)
            );
            session
                .send(HostCommand::Call(CallCommand::End))
                .await
                .unwrap();
            expect(&mut hu, MEDIA_STOP).await;
            assert_eq!(
                expect(&mut hu, MODULE_STATUS).await,
                proto::module_status(proto::VR_MODULE, 0)
            );
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn honda_music_continues_through_navigation_and_siri_without_restart() {
    use openlife_md::{AssistantCommand::*, HostCommand::Assistant};
    replay("20772104", |mut hu, session, host| async move {
        let sink = host.outlet.sink();
        let music = |n: u8| {
            sink.media(Media::Pcm {
                timestamp_ms: u32::from(n) * 20,
                data: vec![n; 4],
            })
        };
        let issue = |cmd| session.try_send(Assistant(cmd)).unwrap();
        sink.media(format());
        expect_start(&mut hu).await;
        sink.navi(Navi::Pcm {
            timestamp_ms: 0,
            data: vec![1, 2],
        });
        for service in [MODULE_STATUS, NAVI_TTS_INIT, NAVI_TTS_DATA] {
            expect(&mut hu, service).await;
        }
        music(1);
        assert_eq!(expect(&mut hu, MEDIA_DATA).await, [1; 4]);

        // Start alone must retire Ch4 even if the host omitted Navi::Ended.
        issue(Start { microphone: true });
        for service in [NAVI_TTS_END, MODULE_STATUS, MIC_RECOG_START, MODULE_STATUS] {
            expect(&mut hu, service).await;
        }
        music(2);
        assert_eq!(expect(&mut hu, MEDIA_DATA).await, [2; 4]);

        issue(Reply);
        issue(Data {
            timestamp_ms: 0,
            data: vec![3, 4],
        });
        for service in [
            MIC_RECORD_END,
            MODULE_STATUS,
            MODULE_STATUS,
            VR_INIT,
            VR_DATA,
        ] {
            expect(&mut hu, service).await;
        }
        music(3);
        assert_eq!(expect(&mut hu, MEDIA_DATA).await, [3; 4]);

        issue(End);
        expect(&mut hu, MODULE_STATUS).await;
        expect(&mut hu, VR_STOP).await;
        music(4);
        assert_eq!(expect(&mut hu, MEDIA_DATA).await, [4; 4]);
    })
    .await;
}

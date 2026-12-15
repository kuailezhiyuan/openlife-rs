use super::*;
use crate::{link::Subscriptions, outlet::Sink, subscription::MEDIA};

const LIMITED: &str = "20062100";
const OTHER: &str = "21350001";
const OVERSIZE: &str = "20062109";

#[derive(Default)]
struct Filter {
    channel: Option<String>,
    require_subscription: bool,
}

impl SessionBehavior for Filter {
    fn subscriptions(&self) -> Subscriptions {
        Subscriptions {
            media: self.require_subscription,
            ..Default::default()
        }
    }

    fn on_event(&mut self, _: std::time::Instant, event: SessionEvent) -> Vec<SessionAction> {
        match event {
            SessionEvent::ChannelId(channel) => self.channel = channel,
            SessionEvent::Host(HostNavigation::SourceChanged) => {}
            _ => return Vec::new(),
        }
        vec![SessionAction::ResendNowPlaying]
    }

    fn filters_media(&self) -> bool {
        true
    }

    fn filter_media(&mut self, track: &mut Track, art: &mut Option<Vec<u8>>) {
        match self.channel.as_deref() {
            Some(LIMITED) => {
                if let Some(title) = &mut track.song {
                    title.truncate(title.floor_char_boundary(5));
                }
                if let Some(artist) = &mut track.artist {
                    artist.truncate(artist.floor_char_boundary(4));
                }
                if art.as_ref().is_some_and(|bytes| bytes.len() > 2) {
                    *art = None;
                }
            }
            Some(OVERSIZE) if art.is_some() => *art = Some(vec![1; proto::MAX_ARTWORK + 1]),
            _ => {}
        }
    }
}

fn filtered(require_subscription: bool) -> Watched {
    Watched {
        behavior: Some(Box::new(move || {
            Box::new(Filter {
                require_subscription,
                ..Default::default()
            })
        })),
        ..Default::default()
    }
}

fn media_ports(host: &dyn Delegate) -> Ports<'_> {
    ports(
        Arc::new(Outlet::new()),
        host,
        home(),
        Arc::new(Report::new()),
        no_location(),
    )
}

struct Panel {
    car: Car,
    sink: Arc<Sink>,
    report: Arc<Report>,
    track: Track,
}

async fn connect<F: std::future::Future<Output = ()>>(
    ports: &Ports<'_>,
    drive: impl FnOnce(Panel) -> F,
) {
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let panel = Panel {
        car: Car { pipe },
        sink: ports.outlet.sink(),
        report: ports.report.clone(),
        track: Track::default(),
    };
    let settings = Machine::default();
    let (result, ()) = tokio::join!(run(device, &settings, None, ports), drive(panel));
    result.expect("session ends on disconnect");
}

impl Panel {
    async fn expect_music_start(&mut self, rate: u32) {
        let format = proto::media_init(rate, 2);
        assert_eq!(self.car.expect(MEDIA_INIT).await.body, format);
        self.car.expect(MEDIA_STOP).await;
        assert_eq!(self.car.expect(MEDIA_INIT).await.body, format);
        self.car.expect(MODULE_STATUS).await;
        self.car.expect(MODULE_STATUS).await;
    }

    async fn report_channel(&mut self, channel: &str) {
        self.car.send(HU_STATISTIC_INFO, &statistics(channel)).await;
        assert_eq!(self.car.expect_statistics_reply().await.body, [8, 1]);
    }

    fn artwork(&self, bytes: &[u8]) {
        self.sink.playing(NowPlaying::Artwork(bytes.to_vec()));
    }

    // A title without a duration keeps the cached cover. Its reply also
    // confirms that any earlier artwork on the same queue has been handled.
    async fn title(&mut self, title: &str, cover: &[u8]) {
        self.track.song = Some(title.into());
        self.sink.playing(NowPlaying::Track(self.track.clone()));
        self.expect_cover(cover).await;
    }

    async fn expect_cover(&mut self, cover: &[u8]) {
        let message = self.car.next().await;
        self.check_cover(&message, cover);
    }

    fn check_cover(&self, message: &frame::Message, cover: &[u8]) {
        assert_eq!(message.service_type, MEDIA_INFO);
        assert_eq!(message.body, rebuilt(&message.body, &self.track, cover));
        let reported = self.report.artwork();
        assert_eq!(
            reported.as_ref().map(|art| art.bytes.as_slice()),
            (!cover.is_empty()).then_some(cover)
        );
    }
}

#[test]
fn a_running_stream_has_28_pcm_slots_and_returns_an_empty_queue_on_reconnect() {
    let outlet = Outlet::new();
    let sink = outlet.sink();
    let mut rx = outlet.take_media().unwrap();
    for timestamp_ms in 0..32 {
        sink.media(Media::Pcm {
            timestamp_ms,
            data: vec![0; 4096],
        });
    }
    sink.media(Media::Ended);
    sink.media(Media::Format {
        rate: 48_000,
        channels: 2,
    });
    for n in 0..28 {
        assert!(
            matches!(rx.try_recv(), Ok((_, Media::Pcm { timestamp_ms, .. })) if timestamp_ms == n)
        );
    }
    assert!(matches!(rx.try_recv(), Ok((_, Media::Ended))));
    assert!(matches!(rx.try_recv(), Ok((_, Media::Format { .. }))));
    sink.media(Media::Ended);
    outlet.return_media(rx);
    assert!(outlet.take_media().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn media_backlog_preserves_stop_and_the_next_format_in_order() {
    let host = Watched::default();
    let ports = media_ports(&host);
    for (packets, accepted, next_rate) in [(18, 18, 48_000), (32, 27, 44_100)] {
        connect(&ports, |mut panel| async move {
            panel.car.introduce(OTHER).await;
            // The initial Format shares the 28 normal slots with the PCM burst.
            panel.sink.media(Media::Format {
                rate: 48_000,
                channels: 2,
            });
            for n in 0..packets {
                panel.sink.media(Media::Pcm {
                    timestamp_ms: n * 1024 / 48,
                    data: vec![n as u8; 4096],
                });
            }
            panel.sink.media(Media::Ended);
            panel.sink.media(Media::Format {
                rate: next_rate,
                channels: 2,
            });

            panel.expect_music_start(48_000).await;
            for n in 0..accepted {
                let pcm = panel.car.expect(MEDIA_DATA).await;
                assert_eq!(pcm.timestamp_ms, Some(n * 1024 / 48));
                assert_eq!(pcm.body, vec![n as u8; 4096]);
            }
            panel.car.expect(MEDIA_STOP).await;
            panel.expect_music_start(next_rate).await;
            panel.sink.media(Media::Pcm {
                timestamp_ms: 0,
                data: vec![9; 4],
            });
            assert_eq!(panel.car.expect(MEDIA_DATA).await.body, [9; 4]);
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn control_and_speech_precede_alternating_music_and_video_on_each_connection() {
    let host = Watched::default();
    let ports = media_ports(&host);
    for extra_input in [0, 2] {
        connect(&ports, async |mut panel| {
            let car = &mut panel.car;
            car.handshake(asked()).await;
            car.start_the_encoder().await;
            car.expect(VIDEO_HEARTBEAT).await;

            // Queue all lanes without yielding to the writer.
            // Two extra HU messages bring the handshake's six inputs to eight.
            for _ in 0..extra_input {
                car.send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
                    .await;
            }
            for n in 0..5 {
                panel.sink.media(Media::Pcm {
                    timestamp_ms: n,
                    data: vec![n as u8, 0],
                });
                if n < 3 {
                    panel.sink.video(vec![n as u8], n == 0);
                }
            }
            panel.sink.navi(Navi::Pcm {
                timestamp_ms: 0,
                data: vec![9, 0],
            });
            panel.sink.navi(Navi::Ended);
            host.handle()
                .try_send(HostCommand::Navigation(HostNavigation::RouteStarted(
                    RouteId(1),
                )))
                .unwrap();
            car.expect(MODULE_STATUS).await;
            car.expect(NAVI_TTS_INIT).await;
            car.expect(NAVI_TTS_DATA).await;
            car.expect(NAVI_TTS_END).await;
            for n in 0..5 {
                assert_eq!(car.expect(MEDIA_DATA).await.body, [n, 0]);
                if n < 3 {
                    assert_eq!(car.expect(VIDEO_DATA).await.body, [n]);
                }
            }
        })
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_prompt_and_an_open_assistant_both_make_progress_before_music() {
    use crate::{AssistantCommand, AudioCommand, HostCommand::Assistant};
    struct Speech;
    impl SessionBehavior for Speech {
        fn assistant(&mut self, command: AssistantCommand) -> Vec<AudioCommand> {
            match command {
                AssistantCommand::Reply => vec![AudioCommand::VrInit {
                    rate: 16_000,
                    channels: 1,
                }],
                AssistantCommand::Data { timestamp_ms, data } => {
                    vec![AudioCommand::VrData { timestamp_ms, data }]
                }
                AssistantCommand::End => vec![AudioCommand::VrStop],
                AssistantCommand::Listen => Vec::new(),
            }
        }
    }
    let host = Watched {
        behavior: Some(Box::new(|| Box::new(Speech))),
        ..Default::default()
    };
    connect(&media_ports(&host), async |mut panel| {
        let car = &mut panel.car;
        car.introduce(OTHER).await;
        let session = host.handle();
        session
            .send(Assistant(AssistantCommand::Reply))
            .await
            .unwrap();
        car.expect(VR_INIT).await;
        for timestamp_ms in [0, 20, 40] {
            panel.sink.navi(Navi::Pcm {
                timestamp_ms,
                data: vec![1, 2],
            });
            session
                .send(Assistant(AssistantCommand::Data {
                    timestamp_ms,
                    data: vec![3, 4],
                }))
                .await
                .unwrap();
        }
        session
            .send(Assistant(AssistantCommand::End))
            .await
            .unwrap();
        panel.sink.media(Media::Ended);
        for t in [0, 20, 40] {
            assert_eq!(car.expect(VR_DATA).await.timestamp_ms, Some(t));
        }
        car.expect(VR_STOP).await;
        car.expect(NAVI_TTS_INIT).await;
        for t in [0, 20, 40] {
            assert_eq!(car.expect(NAVI_TTS_DATA).await.timestamp_ms, Some(t));
        }
        car.expect(MEDIA_STOP).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn music_waiting_behind_an_unconfirmed_write_can_expire_without_blocking_control() {
    use super::transport::{confirm_info, gated_info, Gated};
    struct Expiring;
    impl SessionBehavior for Expiring {
        fn media_max_age(&self) -> Option<Duration> {
            Some(Duration::from_millis(300))
        }
    }
    let host = Watched {
        behavior: Some(Box::new(|| Box::new(Expiring))),
        ..Default::default()
    };
    let ports = media_ports(&host);
    let sink = ports.outlet.sink();
    let (device, pipe) = tokio::io::duplex(65536);
    let (tx, mut gates) = tokio::sync::mpsc::channel(1);
    let peer = async move {
        let mut car = Car { pipe };
        let info = gated_info(&mut car, &mut gates).await;
        confirm_info(&mut car, info).await;
        let enqueue = |n| {
            sink.media(Media::Pcm {
                timestamp_ms: n,
                data: vec![n as u8, 0],
            })
        };
        enqueue(1);
        enqueue(2);
        assert_eq!(car.expect(MEDIA_DATA).await.body, [1, 0]);
        let first = gates.try_recv().unwrap();
        car.ask(&[MEDIA]).await;
        tokio::time::advance(Duration::from_millis(301)).await;
        enqueue(3);
        sink.media(Media::Ended);
        first.send(Ok(())).unwrap();
        assert_eq!(car.expect(MEDIA_DATA).await.body, [3, 0]);
        gates.try_recv().unwrap().send(Ok(())).unwrap();
        car.expect(MEDIA_STOP).await;
    };
    let machine = Machine::default();
    let (result, ()) = tokio::join!(
        run_transport(Gated(device, tx), &machine, None, &ports),
        peer
    );
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn assistant_reply_queued_during_a_large_idr_precedes_more_video_and_music() {
    use crate::AssistantCommand::{Data, End, Reply};
    use tokio::io::AsyncReadExt;
    let host = Watched::default();
    let ports = media_ports(&host);
    connect(&ports, async |mut panel| {
        let car = &mut panel.car;
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        car.expect(VIDEO_HEARTBEAT).await;
        // A complete IDR cannot fit in the 64 KiB link. Once the writer
        // starts it, new commands must wait until the last byte is sent.
        let idr = vec![42; 128 * 1024];
        panel.sink.video(idr.clone(), true);
        assert_eq!(car.pipe.read_u32().await.unwrap(), frame::VIDEO);
        let mut body = vec![0; car.pipe.read_u32().await.unwrap() as usize];
        panel.sink.video(vec![2], false);
        panel.sink.video(vec![3], false);
        panel.sink.media(Media::Pcm {
            timestamp_ms: 0,
            data: vec![4, 5],
        });
        for command in [
            Reply,
            Data {
                timestamp_ms: 20,
                data: vec![7, 8],
            },
            End,
        ] {
            host.handle()
                .try_send(HostCommand::Assistant(command))
                .unwrap();
        }
        car.pipe.read_exact(&mut body).await.unwrap();
        assert_eq!(frame::decode(frame::VIDEO, &body).unwrap().body, idr);
        car.expect(MODULE_STATUS).await;
        car.expect(VR_INIT).await;
        assert_eq!(car.expect(VR_DATA).await.body, [7, 8]);
        car.expect(VR_STOP).await;
        car.expect(MODULE_STATUS).await;
        assert_eq!(car.expect(MEDIA_DATA).await.body, [4, 5]);
        assert_eq!(car.expect(VIDEO_DATA).await.body, [2]);
        assert_eq!(car.expect(VIDEO_DATA).await.body, [3]);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn late_channel_filters_text_and_cover_together_and_replay_restores_the_original() {
    let watched = filtered(false);
    connect(&media_ports(&watched), |mut panel| async move {
        panel.car.greet(2).await;
        panel.artwork(b"picture");
        let original = Track {
            song: Some("ab路z".into()),
            artist: Some("🎵🎵".into()),
            album: Some("Album".into()),
            ..Default::default()
        };
        panel.track = original.clone();
        panel.sink.playing(NowPlaying::Track(original.clone()));
        panel.expect_cover(b"picture").await;
        panel.report_channel(LIMITED).await;
        panel.track.song = Some("ab路".into());
        panel.track.artist = Some("🎵".into());
        panel.expect_cover(no_cover()).await;
        assert_eq!(panel.report.song_json()["song"], "ab路z");
        assert_eq!(panel.report.song_json()["artist"], "🎵🎵");

        panel.sink.playing(NowPlaying::Track(Track {
            album: Some("B".into()),
            ..Default::default()
        }));
        panel.track.album = Some("B".into());
        panel.expect_cover(no_cover()).await;
        panel.report_channel(OTHER).await;
        panel.track = Track {
            album: Some("B".into()),
            ..original
        };
        panel.expect_cover(b"picture").await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn replay_filters_the_latest_art_including_an_explicit_empty_picture() {
    let watched = &filtered(false);
    connect(&media_ports(watched), |mut panel| async move {
        panel.car.introduce(LIMITED).await;
        panel.artwork(b"12");
        panel.title("A", b"12").await;
        panel.artwork(b"123");
        panel.expect_cover(no_cover()).await;
        watched
            .handle()
            .send(HostCommand::Navigation(HostNavigation::SourceChanged))
            .await
            .unwrap();
        panel.expect_cover(no_cover()).await;
        panel.artwork(no_cover());
        panel.expect_cover(no_cover()).await;
        panel.report_channel(OTHER).await;
        panel.expect_cover(no_cover()).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_stopped_subscription_blocks_replay_but_keeps_the_latest_song_and_filter() {
    let watched = &filtered(true);
    connect(&media_ports(watched), |mut panel| async move {
        panel.car.introduce(OTHER).await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
            .await;
        panel.car.ask(&[MEDIA]).await;
        panel.artwork(b"123");
        panel.title("abcdef", b"123").await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[MEDIA]))
            .await;
        panel.report_channel(LIMITED).await;
        // The verdict precedes the filter callback. Wait until it has run.
        panel.car.ask(&[MEDIA]).await;
        assert!(panel.report.artwork().is_none());
        panel.sink.playing(NowPlaying::Track(Track {
            song: Some("updated".into()),
            ..Default::default()
        }));
        panel.car.expect_silence(Duration::from_millis(20)).await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
            .await;
        panel.car.ask(&[MEDIA]).await;
        watched
            .handle()
            .send(HostCommand::Navigation(HostNavigation::SourceChanged))
            .await
            .unwrap();
        panel.track.song = Some("updat".into());
        panel.expect_cover(no_cover()).await;
        panel.car.ask(&[MEDIA]).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn filter_output_still_respects_the_protocol_artwork_budget() {
    let watched = filtered(false);
    connect(&media_ports(&watched), |mut panel| async move {
        panel.car.introduce(OVERSIZE).await;
        let fits = vec![2; proto::MAX_ARTWORK];
        panel.artwork(&fits);
        panel.title("A", no_cover()).await;
        panel.report_channel(OTHER).await;
        panel.expect_cover(&fits).await;
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn reconnecting_with_the_same_ports_starts_with_a_fresh_filter_and_empty_song() {
    let watched = filtered(false);
    let ports = media_ports(&watched);
    connect(&ports, |mut panel| async move {
        panel.car.introduce(LIMITED).await;
        panel.artwork(b"123");
        panel.title("A", no_cover()).await;
    })
    .await;
    connect(&ports, |mut panel| async move {
        panel.car.greet(2).await;
        panel.title("abcdef", no_cover()).await;
        panel.artwork(b"fresh");
        panel.expect_cover(b"fresh").await;
    })
    .await;
}

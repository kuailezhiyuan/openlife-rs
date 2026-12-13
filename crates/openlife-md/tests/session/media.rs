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

#[tokio::test(start_paused = true)]
async fn media_backlog_preserves_stop_and_the_next_format_in_order() {
    let host = Watched::default();
    let ports = media_ports(&host);
    for (packets, next_rate) in [(7, 48_000), (32, 44_100)] {
        connect(&ports, |mut panel| async move {
            panel.car.introduce(OTHER).await;
            // Format plus seven packets (14,336 i16 samples) fills the normal backlog.
            panel.sink.media(Media::Format {
                rate: 48_000,
                channels: 2,
            });
            for n in 0..packets {
                panel.sink.media(Media::Pcm {
                    timestamp_ms: n,
                    data: vec![n as u8; 4096],
                });
            }
            panel.sink.media(Media::Ended);
            panel.sink.media(Media::Format {
                rate: next_rate,
                channels: 2,
            });

            panel.expect_music_start(48_000).await;
            for n in 0..7 {
                assert_eq!(panel.car.expect(MEDIA_DATA).await.body, vec![n; 4096]);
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

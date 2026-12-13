use super::*;
use crate::{link::Subscriptions, outlet::Sink, subscription::MEDIA, PolicyPatch};

const LIMITED: &str = "20062100";
const OTHER: &str = "21350001";

fn limit(bytes: usize) -> PolicyPatch {
    PolicyPatch::new().with_max_artwork_bytes(bytes)
}

struct Host {
    updates: watch::Receiver<PolicyPatch>,
    require_subscription: bool,
}

impl Host {
    fn new(initial: PolicyPatch) -> (watch::Sender<PolicyPatch>, Self) {
        let (tx, updates) = watch::channel(initial);
        (
            tx,
            Self {
                updates,
                require_subscription: false,
            },
        )
    }
}

impl Delegate for Host {
    fn policy_override(&self, channel: Option<&str>) -> PolicyPatch {
        match channel {
            None => limit(4),
            Some(LIMITED) => limit(2),
            Some(_) => PolicyPatch::default(),
        }
    }

    fn policy_updates(&self) -> Option<watch::Receiver<PolicyPatch>> {
        Some(self.updates.clone())
    }

    fn subscriptions(&self) -> Subscriptions {
        Subscriptions {
            media: self.require_subscription,
            ..Default::default()
        }
    }

    fn session(&self, _: bool) {}
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> crate::machine::ScreenOverride {
        Default::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        Default::default()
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

#[tokio::test]
async fn default_and_oversized_limits_both_respect_the_protocol_budget() {
    let plain = Watched::default();
    let (_tx, host) = Host::new(limit(usize::MAX));
    for delegate in [&plain as &dyn Delegate, &host] {
        connect(&media_ports(delegate), |mut panel| async move {
            panel.car.introduce(LIMITED).await;
            panel.artwork(&vec![1; proto::MAX_ARTWORK + 1]);
            panel.title("A", no_cover()).await;
            let fits = vec![2; proto::MAX_ARTWORK];
            panel.artwork(&fits);
            panel.expect_cover(&fits).await;
        })
        .await;
    }
}

#[tokio::test]
async fn withdrawing_a_live_override_reapplies_the_channel_limit_immediately() {
    let (tx, host) = Host::new(limit(5));
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(LIMITED).await;
        panel.artwork(b"12345");
        panel.title("A", b"12345").await;

        tx.send(PolicyPatch::default()).unwrap();
        panel.expect_cover(no_cover()).await;
        panel.artwork(b"12");
        panel.expect_cover(b"12").await;
        panel.artwork(b"123");
        panel.title("B", b"12").await;
        panel.artwork(no_cover());
        panel.expect_cover(no_cover()).await;
    })
    .await;
}

#[tokio::test]
async fn re_enabling_artwork_requires_a_fresh_picture() {
    let (tx, host) = Host::new(PolicyPatch::default());
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(OTHER).await;
        panel.artwork(b"old");
        panel.title("A", b"old").await;
        tx.send(limit(0)).unwrap();
        panel.expect_cover(no_cover()).await;
        panel.artwork(b"discarded");
        panel.title("B", no_cover()).await;

        tx.send(PolicyPatch::default()).unwrap();
        panel.title("C", no_cover()).await;
        panel.artwork(b"fresh");
        panel.expect_cover(b"fresh").await;
    })
    .await;
}

#[tokio::test]
async fn a_closed_watch_keeps_its_last_limit_across_channel_changes() {
    let (tx, host) = Host::new(PolicyPatch::default());
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(LIMITED).await;
        panel.artwork(b"12");
        panel.title("A", b"12").await;
        tx.send(limit(0)).unwrap();
        drop(tx);
        panel.expect_cover(no_cover()).await;

        panel.car.send(HU_STATISTIC_INFO, &statistics(OTHER)).await;
        panel.car.expect(MD_AUTHEN_RESULT).await;
        panel.artwork(b"1");
        panel.title("B", no_cover()).await;
    })
    .await;
}

#[tokio::test]
async fn zero_still_accepts_an_explicit_empty_picture() {
    let (_tx, host) = Host::new(limit(0));
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(OTHER).await;
        panel.artwork(b"1");
        panel.title("A", no_cover()).await;
        panel.artwork(no_cover());
        panel.expect_cover(no_cover()).await;
    })
    .await;
}

#[tokio::test]
async fn late_statistics_evict_the_cover_and_a_later_relaxation_does_not_restore_it() {
    let (_tx, host) = Host::new(PolicyPatch::default());
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.send(HU_INFO, &[]).await;
        for service in [
            FOREGROUND,
            MD_INFO,
            SCREEN_ON,
            FEATURE_CONFIG_REQUEST,
            MODULE_STATUS,
        ] {
            panel.car.expect(service).await;
        }
        panel.artwork(b"12345");
        panel.title("A", no_cover()).await;
        panel.artwork(b"1234");
        panel.expect_cover(b"1234").await;

        panel
            .car
            .send(HU_STATISTIC_INFO, &statistics(LIMITED))
            .await;
        // Both messages belong to the same statistics packet.
        let first = panel.car.next().await;
        if first.service_type == MD_AUTHEN_RESULT {
            panel.expect_cover(no_cover()).await;
        } else {
            panel.check_cover(&first, no_cover());
            panel.car.expect(MD_AUTHEN_RESULT).await;
        }
        panel.car.send(HU_STATISTIC_INFO, &statistics(OTHER)).await;
        panel.car.expect(MD_AUTHEN_RESULT).await;
        panel.title("B", no_cover()).await;
        panel.artwork(b"12345");
        panel.expect_cover(b"12345").await;
    })
    .await;
}

#[tokio::test]
async fn a_stopped_subscription_clears_the_report_without_sending_metadata() {
    let (_tx, mut host) = Host::new(PolicyPatch::default());
    host.require_subscription = true;
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(OTHER).await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
            .await;
        panel.car.ask(&[MEDIA]).await;
        panel.artwork(b"123");
        panel.title("A", b"123").await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[MEDIA]))
            .await;
        panel
            .car
            .send(HU_STATISTIC_INFO, &statistics(LIMITED))
            .await;
        panel.car.expect(MD_AUTHEN_RESULT).await;
        panel.car.ask(&[MEDIA]).await;
        assert!(panel.report.artwork().is_none());
    })
    .await;
}

#[tokio::test]
async fn reconnecting_with_the_same_ports_reads_the_latest_snapshot_and_new_channel() {
    let (tx, host) = Host::new(PolicyPatch::default());
    let ports = media_ports(&host);
    connect(&ports, |mut panel| async move {
        panel.car.introduce(LIMITED).await;
        panel.artwork(b"123");
        panel.title("A", no_cover()).await;
        panel.artwork(b"12");
        panel.expect_cover(b"12").await;
    })
    .await;

    tx.send(limit(3)).unwrap();
    connect(&ports, |mut panel| async move {
        panel.car.introduce(OTHER).await;
        panel.artwork(b"1234");
        panel.title("B", no_cover()).await;
        panel.artwork(b"123");
        panel.expect_cover(b"123").await;

        // With the runtime limit removed, only OTHER allows this picture.
        tx.send(PolicyPatch::default()).unwrap();
        panel.artwork(b"12345");
        panel.expect_cover(b"12345").await;
    })
    .await;
}

#[tokio::test]
async fn closed_watch_is_removed_and_cannot_wake_select_again() {
    use futures_util::FutureExt;
    let (tx, rx) = watch::channel(PolicyPatch::default());
    let mut updates = Some(rx);
    drop(tx);
    assert!(!policy_changed(&mut updates).await);
    assert!(updates.is_none());
    assert!(policy_changed(&mut updates).now_or_never().is_none());
}

#[tokio::test]
async fn another_limit_can_arrive_while_the_empty_cover_is_being_written() {
    use tokio::io::AsyncReadExt;
    let (tx, host) = Host::new(limit(10));
    let ports = media_ports(&host);
    let sink = ports.outlet.sink();
    let settings = Machine::default();
    // Only the outer header fits, so the sender cannot finish a write
    // until the peer drains it.
    let (device, pipe) = tokio::io::duplex(8);
    let peer = async move {
        let mut car = Car { pipe };
        let mut track = Track {
            song: Some("A".into()),
            ..Default::default()
        };
        sink.playing(NowPlaying::Artwork(vec![1; 10]));
        sink.playing(NowPlaying::Track(track.clone()));
        let initial = car.expect(MEDIA_INFO).await;
        assert_eq!(initial.body, rebuilt(&initial.body, &track, &[1; 10]));

        tx.send(limit(5)).unwrap();
        sink.playing(NowPlaying::Artwork(vec![2; 4]));
        let mut header = [0; 8];
        car.pipe.read_exact(&mut header).await.unwrap();
        tx.send(limit(0)).unwrap();
        let mut reader = header.as_slice().chain(&mut car.pipe);
        let chunk = frame::read_chunk(&mut reader).await.unwrap().unwrap();
        let cleared = frame::decode(chunk.channel, &chunk.body).unwrap();
        assert_eq!(cleared.service_type, MEDIA_INFO);
        assert_eq!(cleared.body, rebuilt(&cleared.body, &track, no_cover()));

        track.song = Some("B".into());
        sink.playing(NowPlaying::Track(track.clone()));
        let next = car.expect(MEDIA_INFO).await;
        assert_eq!(next.body, rebuilt(&next.body, &track, no_cover()));
    };
    let peer = tokio::time::timeout(Duration::from_secs(3), peer);
    let (result, completed) = tokio::join!(run(device, &settings, None, &ports), peer);
    completed.expect("the blocked write resumes");
    result.unwrap();
    assert!(ports.report.artwork().is_none());
}

fn text_limits(title: usize, artist: usize) -> PolicyPatch {
    PolicyPatch::new()
        .with_max_title_bytes(crate::Override::Set(title))
        .with_max_artist_bytes(crate::Override::Set(artist))
}

#[tokio::test]
async fn text_limits_clip_only_the_wire_and_refresh_on_visible_changes() {
    let (tx, host) = Host::new(text_limits(5, 4));
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(OTHER).await;
        let original = Track {
            song: Some("ab路z".into()),
            artist: Some("🎵🎵".into()),
            album: Some("Album".into()),
            ..Track::default()
        };
        panel.sink.playing(NowPlaying::Track(original.clone()));
        panel.track = Track {
            song: Some("ab路".into()),
            artist: Some("🎵".into()),
            ..original.clone()
        };
        panel.expect_cover(no_cover()).await;
        tx.send(text_limits(4, 3)).unwrap();
        panel.track.song = Some("ab".into());
        panel.track.artist = Some(String::new());
        panel.expect_cover(no_cover()).await;
        assert_eq!(panel.report.song_json()["song"], "ab路z");
        assert_eq!(panel.report.song_json()["artist"], "🎵🎵");

        // Different budgets, identical UTF-8 prefixes. The next message must
        // already carry the new album rather than a duplicate of the old one.
        tx.send(text_limits(3, 2)).unwrap();
        panel.sink.playing(NowPlaying::Track(Track {
            album: Some("B".into()),
            ..Default::default()
        }));
        panel.track.album = Some("B".into());
        panel.expect_cover(no_cover()).await;
        tx.send(text_limits(0, 0)).unwrap();
        panel.track.song = Some(String::new());
        panel.expect_cover(no_cover()).await;
        tx.send(PolicyPatch::new()).unwrap();
        panel.track = Track {
            album: Some("B".into()),
            ..original
        };
        panel.expect_cover(no_cover()).await;
    })
    .await;
}

#[tokio::test]
async fn artwork_and_ascii_changes_are_published_together() {
    let (tx, host) = Host::new(limit(8));
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(OTHER).await;
        panel.artwork(b"old");
        panel.title("abcdef", b"old").await;
        tx.send(text_limits(3, 0).with_max_artwork_bytes(0))
            .unwrap();
        panel.track.song = Some("abc".into());
        panel.expect_cover(no_cover()).await;
        panel.car.ask(&[MEDIA]).await;
    })
    .await;
}

#[tokio::test]
async fn stopped_subscription_blocks_text_refresh_until_another_update_after_start() {
    let (tx, mut host) = Host::new(PolicyPatch::default());
    host.require_subscription = true;
    connect(&media_ports(&host), |mut panel| async move {
        panel.car.introduce(OTHER).await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
            .await;
        panel.car.ask(&[MEDIA]).await;
        panel.title("abc", no_cover()).await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_STOP, &module_list(&[MEDIA]))
            .await;
        panel.car.ask(&[MEDIA]).await;
        tx.send(text_limits(1, 0)).unwrap();
        // Force policy resolution while stopped and use the reply as a barrier.
        panel.car.send(HU_STATISTIC_INFO, &statistics(OTHER)).await;
        panel.car.expect(MD_AUTHEN_RESULT).await;
        panel
            .car
            .send(HU_DATA_SUBSCRIBE_START, &module_list(&[MEDIA]))
            .await;
        panel.car.ask(&[MEDIA]).await;
        panel.sink.playing(NowPlaying::Track(Track {
            song: Some("def".into()),
            ..Default::default()
        }));
        panel.track.song = Some("d".into());
        panel.expect_cover(no_cover()).await;
    })
    .await;
}

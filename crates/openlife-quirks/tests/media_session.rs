//! Black-box USB-duplex sessions using only the public MD and matcher APIs.
use openlife_md::{
    channels::ChannelEntry,
    frame,
    link::{Delegate, Input, Location, Voice},
    machine::{Machine, ScreenOverride},
    outlet::Outlet,
    proto::{self, Field, Fields},
    service::*,
    session, Command, NowPlaying, Override, PolicyPatch, Ports, Track,
};
use openlife_quirks::Matcher;
use std::{future::Future, io, pin::Pin, sync::Arc, time::Duration};
use tokio::{io::DuplexStream, sync::watch};

struct Host {
    matcher: Matcher,
    updates: watch::Receiver<PolicyPatch>,
}

impl Delegate for Host {
    fn policy_override(&self, channel: Option<&str>) -> PolicyPatch {
        self.matcher.resolve_patch(channel, PolicyPatch::new())
    }
    fn policy_updates(&self) -> Option<watch::Receiver<PolicyPatch>> {
        Some(self.updates.clone())
    }
    fn session(&self, _: bool) {}
    fn screen_named(&self, _: u32, _: u32, _: u32) {}
    fn channel_id(&self, _: Option<&str>) {}
    fn screen_chosen(&self) -> ScreenOverride {
        Default::default()
    }
    fn channel_entry(&self, _: Option<&str>) -> ChannelEntry {
        Default::default()
    }
}
impl Input for Host {
    fn press(&self, _: Command) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}
impl Location for Host {
    fn fix(&self, _: &str) {}
}
impl Voice for Host {
    fn mic(&self, _: &[u8]) {}
}

async fn send(pipe: &mut DuplexStream, id: u32, body: &[u8]) {
    let message = frame::encode(frame::CMD, id, 0, body);
    frame::write_chunk(pipe, frame::CMD, &message)
        .await
        .unwrap();
}
async fn expect(pipe: &mut DuplexStream, id: u32) -> Vec<u8> {
    let chunk = frame::read_chunk(pipe).await.unwrap().unwrap();
    let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
    assert_eq!(msg.service_type, id);
    msg.body
}

fn check_fields(body: &[u8], title: &str, artist: &str, cover: &[u8]) {
    let mut fields = Fields::new(body);
    let mut actual = Vec::new();
    while let Some(field) = fields.next_field() {
        if let Field::Bytes {
            number: number @ (2 | 3 | 5),
            value,
        } = field
        {
            actual.push((number, value));
        }
    }
    assert_eq!(
        actual,
        [(2, title.as_bytes()), (3, artist.as_bytes()), (5, cover)]
    );
}

async fn exercise(channel: &str, art_size: usize, expected_art: usize, truncate: bool) {
    let (tx, updates) = watch::channel(PolicyPatch::new());
    let host = Arc::new(Host {
        matcher: Matcher::default(),
        updates,
    });
    let ports = Ports {
        delegate: &*host,
        input: host.clone(),
        voice: host.clone(),
        location: host.clone(),
        home: Default::default(),
        report: Default::default(),
        outlet: Arc::new(Outlet::new()),
    };
    let sink = ports.outlet.sink();
    let (stream, mut pipe) = tokio::io::duplex(65536);
    let settings = Machine::default();
    let peer = async move {
        send(&mut pipe, HU_PROTOCOL_VERSION, &[8, 2, 16, 0]).await;
        expect(&mut pipe, MATCH_STATUS).await;
        let mut stats = Vec::new();
        proto::put_str(&mut stats, 4, channel);
        send(&mut pipe, HU_STATISTIC_INFO, &stats).await;
        send(&mut pipe, HU_INFO, &[]).await;
        for id in [
            FOREGROUND,
            SCREEN_ON,
            MD_INFO,
            MD_AUTHEN_RESULT,
            FEATURE_CONFIG_REQUEST,
            CAR_DATA_SUBSCRIBE,
            MODULE_STATUS,
        ] {
            expect(&mut pipe, id).await;
        }
        // Check both three- and four-byte characters against the 255-byte limit.
        let title = "路".repeat(86);
        let artist = "🎵".repeat(64);
        let art = vec![0x55; art_size];
        sink.playing(NowPlaying::Artwork(art.clone()));
        sink.playing(NowPlaying::Track(Track {
            song: Some(title.clone()),
            artist: Some(artist.clone()),
            ..Default::default()
        }));
        let body = expect(&mut pipe, MEDIA_INFO).await;
        if truncate {
            check_fields(&body, &"路".repeat(85), &"🎵".repeat(63), &[]);
            tx.send(PolicyPatch::new().with_max_title_bytes(Override::Disabled))
                .unwrap();
            check_fields(
                &expect(&mut pipe, MEDIA_INFO).await,
                &title,
                &"🎵".repeat(63),
                &[],
            );
            tx.send(PolicyPatch::new()).unwrap();
            check_fields(
                &expect(&mut pipe, MEDIA_INFO).await,
                &"路".repeat(85),
                &"🎵".repeat(63),
                &[],
            );
            sink.playing(NowPlaying::Track(Track {
                song: Some(format!("{}中", "a".repeat(254))),
                artist: Some("b".repeat(256)),
                ..Default::default()
            }));
            check_fields(
                &expect(&mut pipe, MEDIA_INFO).await,
                &"a".repeat(254),
                &"b".repeat(255),
                &[],
            );
        } else {
            check_fields(&body, &title, &artist, &art[..expected_art]);
        }
    };
    tokio::time::timeout(Duration::from_secs(4), async {
        let (result, ()) = tokio::join!(session::run(stream, &settings, None, &ports), peer);
        result.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn honda_limits_utf8_text_and_sends_an_empty_artwork_field() {
    exercise("20772104", 8, 0, true).await;
}

#[tokio::test]
async fn mazda_uses_decimal_bytes_and_an_unmatched_channel_keeps_defaults() {
    exercise("20622111", 12_000, 12_000, false).await;
    exercise("20622111", 12_001, 0, false).await;
    exercise("206221110", 12_001, 12_001, false).await;
}

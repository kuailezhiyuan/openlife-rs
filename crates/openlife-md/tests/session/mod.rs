use super::inbound::{action_name, command_for, command_for_control, hex, listed};
use super::*;
mod audio;
mod close;
mod handshake;
mod media;
mod navigation;
mod panel;
mod protocol;
mod tts;
mod video;

use crate::link::{Delegate, Event, Input, Location};
use crate::machine::{ChannelEntry, Machine};
use crate::outlet::Outlet;
use crate::report::Report;
use crate::{
    HostCommand, HostNavigation, PanelInput, RouteId, SessionAction, SessionBehavior, SessionEvent,
    SessionHandle, StandardBehavior,
};
use openlife_proto::auth;
use openlife_proto::input::*;
use openlife_proto::media::{Media, Navi, Voice};
use openlife_proto::now_playing::{NowPlaying, Track};
use openlife_proto::press::{Command, PHONE_DROP, PHONE_HOOK_SWITCH, PHONE_MUTE};
use openlife_proto::service::*;
use openlife_proto::transport::{Multiplexed, Receiver, Sender, Transport, WriteCompletion};
use tokio::sync::Notify;

/// Where the car's position goes, as a test reads it back: the blocks the
/// session handed over, in the order it handed them over.
#[derive(Default)]
struct WatchedLocation(Mutex<Vec<String>>);

impl Location for WatchedLocation {
    fn fix(&self, nmea: &str) {
        self.0.lock().unwrap().push(nmea.to_string());
    }
}

impl WatchedLocation {
    /// The last block, which is what a test about one fix reads.
    fn said(&self) -> String {
        self.0.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

/// A session whose position goes nowhere: the tests that are not about a
/// fix have nothing to read back.
fn no_location() -> Arc<dyn Location> {
    Arc::new(WatchedLocation::default())
}

type BehaviorFactory = Box<dyn Fn() -> Box<dyn SessionBehavior> + Send + Sync>;

/// What a session tells the host, for a test to read back.
#[derive(Default)]
struct Watched {
    events: Mutex<Vec<Event>>,
    behavior: Option<BehaviorFactory>,
    handle: Mutex<Option<SessionHandle>>,
    sessions: Mutex<Vec<bool>>,
    screens: Mutex<Vec<(u32, u32, u32)>>,
    channels: Mutex<Vec<Option<String>>>,
}

impl Watched {
    fn handle(&self) -> SessionHandle {
        self.handle.lock().unwrap().clone().expect("connected")
    }
}

impl Delegate for Watched {
    fn event(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }

    fn connected(&self, session: SessionHandle) {
        *self.handle.lock().unwrap() = Some(session);
    }

    fn behavior(&self) -> Box<dyn SessionBehavior> {
        match &self.behavior {
            Some(factory) => factory(),
            None => Box::<StandardBehavior>::default(),
        }
    }

    fn session(&self, up: bool) {
        self.sessions.lock().unwrap().push(up);
    }

    fn screen_named(&self, width: u32, height: u32, fps: u32) {
        self.screens.lock().unwrap().push((width, height, fps));
    }

    fn channel_id(&self, channel: Option<&str>) {
        self.channels
            .lock()
            .unwrap()
            .push(channel.map(str::to_string));
    }

    fn screen_chosen(&self) -> crate::machine::ScreenOverride {
        crate::machine::ScreenOverride::default()
    }

    /// The one entry of the channel table the tests use: `20062104` is a
    /// panel the table preconfigures, and every other number is not.
    fn channel_entry(&self, channel: Option<&str>) -> ChannelEntry {
        match channel {
            Some("20062104") => ChannelEntry {
                preset: Some(crate::channels::Preset {
                    width: 1920,
                    height: 720,
                    fps: 30,
                }),
            },
            _ => ChannelEntry::default(),
        }
    }
}

/// Where nothing is pressed.
struct NoKeys;

impl Input for NoKeys {
    fn press(&self, _command: Command) -> futures_util::future::BoxFuture<'_, std::io::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// Where nothing is heard: a car with no microphone, which is what every
/// test that is not about one gets.
struct NoMic;

impl crate::link::Voice for NoMic {
    fn mic(&self, _pcm: &[u8]) {}
}

/// A car with a microphone, and what it heard.
struct Mic {
    heard: Mutex<Vec<u8>>,
    arrived: Notify,
}

impl Mic {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            heard: Mutex::new(Vec::new()),
            arrived: Notify::new(),
        })
    }

    /// The next block the car's microphone produced.
    async fn next_block(&self) -> Vec<u8> {
        self.arrived.notified().await;
        self.heard.lock().unwrap().clone()
    }
}

impl crate::link::Voice for Mic {
    fn mic(&self, pcm: &[u8]) {
        self.heard.lock().unwrap().extend_from_slice(pcm);
        self.arrived.notify_one();
    }
}

/// The ports a test runs with: nobody presses anything and the host is
/// `watched`.
fn ports<'a>(
    outlet: Arc<Outlet>,
    watched: &'a dyn Delegate,
    home: Arc<Notify>,
    report: Arc<Report>,
    location: Arc<dyn Location>,
) -> Ports<'a> {
    Ports {
        input: Arc::new(NoKeys),
        delegate: watched,
        home,
        outlet,
        report,
        location,
        voice: Arc::new(NoMic),
    }
}

/// What the panel is given for a song whose app sent no cover: the field is
/// there and it is empty, which is what the phone sends in that case.
fn no_cover() -> &'static [u8] {
    b""
}

/// A bridge with nothing coming down it: heartbeats only, which is what a
/// car sees when no phone is streaming. The video half is taken here so the
/// session finds none, and what it then does is the same as it would with
/// the CarPlay side absent.
fn quiet() -> Arc<Outlet> {
    let outlet = Arc::new(Outlet::new());
    let _ = outlet.take_video();
    outlet
}

use openlife_proto::now_playing::Position;
use std::sync::{Arc, Mutex};
use tokio::io::DuplexStream;

/// The car's control of a module, as the two fields it is.
fn control(module: i32, state: i32) -> proto::ModuleControl {
    proto::ModuleControl { module, state }
}

/// The message the panel should have been given for `track` and `cover`,
/// built again from the message that was: `source` is the moment it was
/// built, which a second build cannot match, so it is taken from `seen`.
/// Every other field — the ones that say what the song is — is compared
/// byte for byte.
fn rebuilt(seen: &[u8], track: &Track, cover: &[u8]) -> Vec<u8> {
    proto::media_info(track, cover, stamp_of(seen))
}

/// The stamp out of a message that carried one: `source` is field 1, a
/// length-delimited string, and it is the first field written. Thirteen
/// bytes of it, so the length is one byte of its own.
fn stamp_of(body: &[u8]) -> &str {
    std::str::from_utf8(&body[2..2 + usize::from(body[1])]).unwrap_or_default()
}

#[test]
fn the_cars_control_of_a_module_reaches_carplay_as_the_command_it_has() {
    // The media HID device has play and pause, so the song is the one
    // module a control turns into something the phone is sent.
    assert_eq!(
        command_for_control(control(proto::MUSIC_MODULE, proto::MUSIC_IDLE)),
        Some(Command::Pause)
    );
    assert_eq!(
        command_for_control(control(proto::MUSIC_MODULE, proto::MUSIC_RUNNING)),
        Some(Command::Play)
    );
    // A navigation or an assistant the car asks to stop has no command
    // behind it: it is reported and left running rather than guessed at.
    assert_eq!(
        command_for_control(control(proto::NAVI_MODULE, proto::NAVI_IDLE)),
        None
    );
    assert_eq!(
        command_for_control(control(proto::VR_MODULE, proto::MODULE_IDLE)),
        None
    );
}

#[test]
fn the_action_a_control_became_is_named_for_the_log() {
    assert_eq!(action_name(Some(Command::Pause)), "pause");
    assert_eq!(action_name(Some(Command::Play)), "play");
    assert_eq!(action_name(None), "none");
}

#[test]
fn a_list_of_carlife_data_modules_is_one_line_of_indexed_fields() {
    // The same list the question, the start and the stop all carry.
    assert_eq!(
        listed(&[0, 1]),
        " moduleID_0=0(turn_by_turn) moduleID_1=1(assistant_guide)"
    );
    assert_eq!(listed(&[9]), " moduleID_0=9(UNKNOWN)");
    assert_eq!(listed(&[]), "");
}

/// The bytes of a message nothing here can read are one run of hex, with no
/// separators to count past: what a person pastes into a decoder.
#[test]
fn a_body_is_written_as_one_run_of_hex() {
    assert_eq!(hex(&[0x00, 0x01, 0xab, 0xff]), "0001abff");
    assert_eq!(hex(&[]), "");
}

/// The other end of the pipe: enough of a car to walk the conversation, and
/// no more. Everything it sends is what the reference sends.
struct Car {
    pipe: DuplexStream,
}

impl Car {
    async fn send(&mut self, service_type: u32, body: &[u8]) {
        let channel = service_type >> 16;
        let message = frame::encode(channel, service_type, 0, body);
        frame::write_chunk(&mut self.pipe, channel, &message)
            .await
            .expect("the car can write");
    }

    /// The next message, whatever it is.
    async fn next(&mut self) -> frame::Message {
        let deadline = Duration::from_secs(2);
        let chunk = tokio::time::timeout(deadline, frame::read_chunk(&mut self.pipe))
            .await
            .expect("something arrived before the deadline")
            .expect("the pipe is intact")
            .expect("the session is still there");
        frame::decode(chunk.channel, &chunk.body).expect("it decodes")
    }

    /// The next message, which is expected to be the one named.
    async fn expect(&mut self, service_type: u32) -> frame::Message {
        let message = self.next().await;
        assert_eq!(
            message.service_type, service_type,
            "expected {service_type:#010x}"
        );
        message
    }

    async fn version(&mut self, major: i32) {
        let mut version = Vec::new();
        proto::put_int(&mut version, 1, major);
        proto::put_int(&mut version, 2, 0);
        self.send(HU_PROTOCOL_VERSION, &version).await;
        assert_eq!(self.expect(MATCH_STATUS).await.body, [8, 1]);
    }

    async fn greet(&mut self, major: i32) -> frame::Message {
        self.version(major).await;
        assert!(self.expect(FOREGROUND).await.body.is_empty());
        assert!(self.expect(SCREEN_ON).await.body.is_empty());
        self.expect(MD_INFO).await
    }

    async fn expect_statistics_reply(&mut self) -> frame::Message {
        let verdict = self.expect(MD_AUTHEN_RESULT).await;
        assert!(self.expect(FEATURE_CONFIG_REQUEST).await.body.is_empty());
        assert!(self.expect(CAR_DATA_SUBSCRIBE).await.body.is_empty());
        verdict
    }

    async fn introduce(&mut self, channel: &str) -> frame::Message {
        self.introduce_as(channel, 3).await
    }

    async fn introduce_as(&mut self, channel: &str, major: i32) -> frame::Message {
        self.greet(major).await;
        self.send(HU_STATISTIC_INFO, &statistics(channel)).await;
        let verdict = self.expect_statistics_reply().await;
        self.send(HU_INFO, &[]).await;
        self.expect(MODULE_STATUS).await;
        verdict
    }

    /// Everything the car asks before it will start the encoder, answering
    /// on `channel`, with `served` expected back — which is what it asked
    /// for unless the channel table preconfigures the screen.
    async fn handshake_on(
        &mut self,
        channel: &str,
        asked: proto::VideoEncoderInfo,
        served: proto::VideoEncoderInfo,
    ) {
        self.introduce(channel).await;

        self.send(HU_VIDEO_ENCODER_INIT, &proto::video_encoder_info(asked))
            .await;
        let answer = self.expect(VIDEO_ENCODER_INIT_DONE).await;
        assert_eq!(proto::decode_video_encoder_info(&answer.body), served);
        self.expect(FOREGROUND).await;
    }

    async fn handshake(&mut self, asked: proto::VideoEncoderInfo) {
        self.handshake_on("20062100", asked, asked).await;
    }

    async fn start_the_encoder(&mut self) {
        self.send(HU_VIDEO_ENCODER_START, &[]).await;
        // START has no reply. Synchronize with the writer before inspecting the encoder.
        self.send(HU_GO_TO_FOREGROUND, &[]).await;
        self.expect(GO_TO_FOREGROUND_RESPONSE).await;
    }

    /// The car asking for another rate, and the rate it is answered with.
    async fn change_rate(&mut self, fps: i32) -> i32 {
        self.send(HU_VIDEO_ENCODER_FRAME_RATE_CHANGE, &proto::frame_rate(fps))
            .await;
        let answer = self.expect(VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE).await;
        proto::decode_frame_rate(&answer.body).expect("the answer carries a rate")
    }

    /// The car asking which data this device can provide, and the answer it
    /// gets back.
    async fn ask(&mut self, modules: &[i32]) -> frame::Message {
        self.send(HU_DATA_SUBSCRIBE, &module_list(modules)).await;
        self.expect(DATA_SUBSCRIBE_DONE).await
    }

    /// Nothing at all on the pipe for this long.
    async fn expect_silence(&mut self, quiet_for: Duration) {
        let heard = tokio::time::timeout(quiet_for, frame::read_chunk(&mut self.pipe)).await;
        assert!(heard.is_err(), "the session spoke when it should not have");
    }
}

/// What the car sends when it asks about a module, or asks to be sent it: a
/// count and that many `{moduleID}` entries.
fn module_list(modules: &[i32]) -> Vec<u8> {
    let mut out = Vec::new();
    proto::put_int(&mut out, 1, modules.len() as i32);
    for module in modules {
        let mut entry = Vec::new();
        proto::put_int(&mut entry, 1, *module);
        proto::put_bytes(&mut out, 2, &entry);
    }
    out
}

fn asked() -> proto::VideoEncoderInfo {
    proto::VideoEncoderInfo {
        width: 1280,
        height: 720,
        frame_rate: 30,
    }
}

/// The size the channel table preconfigures for `20062104`, which is what
/// that number is served instead of what it asks for.
fn preset() -> proto::VideoEncoderInfo {
    proto::VideoEncoderInfo {
        width: 1920,
        height: 720,
        frame_rate: 30,
    }
}

/// What the car answers when asked what vehicle data it has: a count and
/// that many `{moduleID, flag, frequency}` entries.
fn vehicle_list(modules: &[(i32, i32)]) -> Vec<u8> {
    let mut out = Vec::new();
    proto::put_int(&mut out, 1, modules.len() as i32);
    for (module, flag) in modules {
        let mut entry = Vec::new();
        proto::put_int(&mut entry, 1, *module);
        proto::put_int(&mut entry, 2, *flag);
        proto::put_int(&mut entry, 3, 0);
        proto::put_bytes(&mut out, 2, &entry);
    }
    out
}

/// A fix at 30.317880 N, 120.128094 E, 45.6 m up and moving at 12.34 km/h.
fn position() -> Vec<u8> {
    position_with(1)
}

/// The same report with the antenna state given: `-1` is a receiver that has
/// lost its satellites, and it keeps reporting.
fn position_with(antenna_state: i32) -> Vec<u8> {
    let mut body = Vec::new();
    proto::put_int(&mut body, 1, antenna_state);
    proto::put_int(&mut body, 3, 30_317_880);
    proto::put_int(&mut body, 4, 120_128_094);
    proto::put_int(&mut body, 5, 456);
    proto::put_int(&mut body, 6, 1234);
    proto::put_int(&mut body, 7, 900);
    proto::put_int(&mut body, 8, 2026);
    proto::put_int(&mut body, 9, 10);
    proto::put_int(&mut body, 10, 20);
    proto::put_int(&mut body, 11, 14);
    proto::put_int(&mut body, 12, 33);
    proto::put_int(&mut body, 13, 57);
    proto::put_int(&mut body, 20, 35);
    proto::put_int(&mut body, 21, 20);
    body
}

/// The signal a tap on the phone's icon arrives on, and the handle a test
/// fires it with.
fn home() -> Arc<Notify> {
    Arc::new(Notify::new())
}

/// The car's statistics, which is where the channel number it is judged by
/// arrives.
fn statistics(channel: &str) -> Vec<u8> {
    let mut body = Vec::new();
    proto::put_str(&mut body, 2, "7.0.0");
    proto::put_str(&mut body, 4, channel);
    body
}

/// What a phone makes of a car that names this channel.
async fn verdict(channel: String) -> bool {
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        let answer = car.introduce(&channel).await;
        proto::decode_authen_result(&answer.body).expect("a boolean")
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &Machine::default(), None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap()
}

/// A tap on the phone's icon reaches the car as `MSG_CMD_GO_TO_DESKTOP`, with
/// no body: on the phone that icon stands for the car's own interface, so
/// the car is asked to show it.
#[tokio::test]
async fn a_tap_on_our_icon_asks_the_car_for_its_desktop() {
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let tapping = home();
    let tapped = tapping.clone();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(asked()).await;
        tapped.notify_one();
        car.expect(GO_TO_DESKTOP).await
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        tapping,
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &Machine::default(), None, &ports)
        .await
        .expect("the session ends cleanly");

    let message = car.await.expect("the car saw it");
    assert!(message.body.is_empty(), "the command carries no body");
}

#[tokio::test(start_paused = true)]
async fn the_cars_channel_number_is_what_it_is_judged_by() {
    // A number out of the app's own table of 64.
    assert!(verdict("20062100".into()).await);
    // And one that is not in it at all, which the app serves all the same:
    // the rule is a shape, not a list.
    assert!(verdict("21350001".into()).await);
    // The two the app refuses outright.
    assert!(!verdict("20000000".into()).await);
    assert!(!verdict("20000001".into()).await);
    // Anything that is not eight digits starting with a two.
    assert!(!verdict(String::new()).await);
    assert!(!verdict("10011100".into()).await);
}

/// A key of this test's own, in the shape `run` is handed one. Not the real
/// key: what is under test is the road the challenge travels.
fn a_key_of_its_own() -> (String, rsa::RsaPrivateKey) {
    use rsa::pkcs8::EncodePrivateKey;
    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).expect("a key");
    let pem = key
        .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
        .expect("the key writes as PEM")
        .to_string();
    (pem, key)
}

/// The car's challenge is answered with the key the session was given, and
/// the answer is one the car's own check takes.
#[tokio::test]
async fn the_cars_challenge_is_answered_with_the_key_that_was_put_in() {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;

    let (pem, key) = a_key_of_its_own();
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let challenge = "9f2c1a_4.6.0";

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        let mut body = Vec::new();
        proto::put_str(&mut body, 1, challenge);
        car.send(HU_AUTHEN_REQUEST, &body).await;

        let answer = car.expect(MD_AUTHEN_RESPONSE).await;
        // The car reads one string field out of it, which is where the
        // answer is.
        let Some(proto::Field::Bytes { number: 1, value }) =
            proto::Fields::new(&answer.body).next_field()
        else {
            panic!("the answer is not the string field it should be");
        };
        let sealed = BASE64.decode(value).expect("Base64");
        assert_eq!(sealed.len(), 128, "one block of the key the car was given");
        // What the car does with it: the public half, and a comparison with
        // the challenge it sent.
        key.to_public_key()
            .verify(
                rsa::pkcs1v15::Pkcs1v15Sign::new_unprefixed(),
                challenge.as_bytes(),
                &sealed,
            )
            .expect("the car's check passes");
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, auth::Signer::from_pem(&pem), &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

#[tokio::test]
async fn the_handshake_is_answered_and_the_session_is_reported_up_then_down() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        car.expect(VIDEO_HEARTBEAT).await;
        // Dropping the pipe is the car going away.
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    assert_eq!(*watched.sessions.lock().unwrap(), vec![true, false]);
}

/// The car's own screen is what the other half is told to render at: no one
/// else knows how big it is, so it is the car that decides.
#[tokio::test]
async fn the_cars_screen_is_reported_to_the_other_half() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    // Deliberately unlike the fallback, so a report of the fallback would
    // not pass.
    let car_screen = proto::VideoEncoderInfo {
        width: 1920,
        height: 480,
        frame_rate: 24,
    };

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(car_screen).await;
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    assert_eq!(*watched.screens.lock().unwrap(), vec![(1920, 480, 24)]);
}

/// A number the channel table preconfigures is answered with the table's
/// size, not with the one the car asked for: the car's own application is
/// what got its screen wrong, so its idea of the screen is what loses. The
/// table's numbers are stored in place of the car's, which is why the size the
/// other half is told — and the size a touch is measured in — needs no rule of
/// its own.
#[tokio::test]
async fn a_preconfigured_number_is_served_the_size_the_table_names() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake_on("20062104", asked(), preset()).await;
    });

    let status = Arc::new(Report::new());
    let watched = Watched::default();
    let ports = ports(quiet(), &watched, home(), status.clone(), no_location());
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.expect("the car saw its answer");

    // The phone draws the table's size, so that is the size it is told — and
    // this callback is what `/info` reads, so it is also the size the phone
    // is asked for.
    assert_eq!(*watched.screens.lock().unwrap(), vec![(1920, 720, 30)]);
    status.with(|s| {
        // One size, and it is the table's: the car's own numbers were
        // overwritten where they were stored, so this is all there is to read.
        let agreed = s.carlife.agreed.expect("the answer is on the page");
        assert_eq!((agreed.width, agreed.height, agreed.fps), (1920, 720, 30));
        let asked = s.carlife.requested.expect("what the car asked for is kept");
        assert_eq!((asked.width, asked.height), (1280, 720));
    });
}

/// 页面上的物理尺寸是手机被告诉的那个：对角线按协议里的分辨率拆开，再除以
/// 缩放百分比——比例越大，报给手机的尺寸越小，屏幕上的元素越大。
#[tokio::test]
async fn the_panel_size_reported_is_the_scaled_one() {
    let cfg = Machine {
        physical: crate::machine::Physical {
            diagonal_inch: 12.3,
            scale: 150,
        },
        ..Machine::default()
    };
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake_on(
            "20062104",
            asked(),
            proto::VideoEncoderInfo {
                width: 1920,
                height: 720,
                frame_rate: 30,
            },
        )
        .await;
    });

    let status = Arc::new(Report::new());
    let watched = Watched::default();
    let ports = ports(quiet(), &watched, home(), status.clone(), no_location());
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.expect("the car saw its answer");

    status.with(|s| {
        let physical = s.carlife.physical.expect("the panel size is on the page");
        assert_eq!(
            (physical.width_mm, physical.height_mm, physical.scale),
            (195, 73, 150),
            "a 12.3-inch 1920x720 panel at 150%: a smaller panel told to the phone"
        );
    });
}

/// 文件排在渠道表与车机之前：两项都有，表和车机都不作数。
#[tokio::test]
async fn the_settings_file_is_served_before_the_table_and_the_car() {
    let cfg = Machine {
        screen: crate::machine::ScreenOverride {
            size: Some(crate::machine::Size {
                width: 1920,
                height: 1080,
            }),
            fps: Some(60),
        },
        ..Machine::default()
    };
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        // The table preconfigures 1920x720@30 for this number, and the car
        // asks for 1280x720@30: neither is what comes back.
        car.handshake_on(
            "20062104",
            asked(),
            proto::VideoEncoderInfo {
                width: 1920,
                height: 1080,
                frame_rate: 60,
            },
        )
        .await;
    });

    let status = Arc::new(Report::new());
    let watched = Watched::default();
    let ports = ports(quiet(), &watched, home(), status.clone(), no_location());
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.expect("the car saw its answer");

    assert_eq!(*watched.screens.lock().unwrap(), vec![(1920, 1080, 60)]);
    status.with(|s| {
        let agreed = s.carlife.agreed.expect("the answer is on the page");
        assert_eq!((agreed.width, agreed.height, agreed.fps), (1920, 1080, 60));
    });
}

/// 两项各自往下走：文件只选了尺寸，帧率还是渠道表的。
#[tokio::test]
async fn a_size_from_the_file_leaves_the_rate_to_the_table() {
    let cfg = Machine {
        screen: crate::machine::ScreenOverride {
            size: Some(crate::machine::Size {
                width: 1280,
                height: 480,
            }),
            fps: None,
        },
        ..Machine::default()
    };
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake_on(
            "20062104",
            asked(),
            proto::VideoEncoderInfo {
                width: 1280,
                height: 480,
                frame_rate: 30,
            },
        )
        .await;
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.expect("the car saw its answer");
}

/// 文件定死的帧率，车机再来改不作数。
#[tokio::test]
async fn a_rate_the_file_names_is_not_changed_by_the_car() {
    let cfg = Machine {
        screen: crate::machine::ScreenOverride {
            size: None,
            fps: Some(60),
        },
        ..Machine::default()
    };
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(proto::VideoEncoderInfo {
            width: 1280,
            height: 720,
            frame_rate: 60,
        })
        .await;
        assert_eq!(car.change_rate(30).await, 60, "the file's rate stands");
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.expect("the car saw its answer");
}

/// The served size is what the car was answered with, so its touches arrive in
/// that size already.
#[test]
fn a_touch_is_taken_as_it_arrives_on_the_size_in_force() {
    assert_eq!(clamped(1900, 700, (1920, 720)), (1900, 700));
    assert_eq!(clamped(1920, 720, (1920, 720)), (1919, 719));
    assert_eq!(clamped(-5, -5, (1920, 720)), (0, 0));
    assert_eq!(
        clamped(640, 360, (1280, 720)),
        (640, 360),
        "a car the table says nothing about is untouched"
    );
}

/// The bar is the phone's reading plus the time since it, it stops where the
/// song does, and a paused song sits at that stop.
#[test]
fn the_bar_is_the_reading_plus_the_time_since() {
    let at = Instant::now();
    let moving = Playhead {
        elapsed: Duration::from_millis(42_000),
        at,
        moving: true,
    };
    assert_eq!(
        position_at(moving, at + Duration::from_millis(1_500), None),
        43_500
    );
    // A paused song is where it stopped, however long ago that was.
    assert_eq!(
        position_at(
            Playhead {
                moving: false,
                ..moving
            },
            at + Duration::from_secs(5),
            None
        ),
        42_000
    );
    // A song that has run to its length is held there rather than drawn past
    // the end of the panel's bar.
    assert_eq!(
        position_at(moving, at + Duration::from_secs(60), Some(45)),
        45_000
    );
    // A length the phone did not really give is not a limit.
    assert_eq!(
        position_at(moving, at + Duration::from_secs(60), Some(0)),
        102_000
    );
}

/// A rate above 30 is the car's to ask for. Nothing here scales or re-times
/// anything, so agreeing to less than was asked hands the car a picture at
/// half the rate its own panel was built around. `Car::handshake` is what
/// holds this: it compares the answer with the request field by field.
#[tokio::test]
async fn a_frame_rate_above_thirty_is_agreed_to_rather_than_cut_down() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(proto::VideoEncoderInfo {
            width: 1280,
            height: 720,
            frame_rate: 60,
        })
        .await;
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The media channel is told what its samples are before it is given any,
/// and then the sound follows on the channel the format named. A stream that
/// opens with the format the car is already holding is not worth a second
/// message, and the phone's own voice streams are not the car's music.
#[tokio::test]
async fn the_media_channel_is_told_the_format_before_it_is_given_any_sound() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // The music: the stream opens, and then there is sound on it. A
        // start is what a phone sends as one — the player set up, put down
        // and set up again, and then the module idle and running.
        sink.media(Media::Format {
            rate: 44_100,
            channels: 2,
        });
        let init = car.expect(MEDIA_INIT).await;
        assert_eq!(init.body, proto::media_init(44_100, 2));
        // The player is put down and set up again before the song goes on:
        // what a phone does, and what the car is given.
        car.expect(MEDIA_STOP).await;
        let again = car.expect(MEDIA_INIT).await;
        assert_eq!(again.body, proto::media_init(44_100, 2));
        let idle = car.expect(MODULE_STATUS).await;
        assert_eq!(
            idle.body,
            proto::module_status(proto::MUSIC_MODULE, proto::MUSIC_IDLE)
        );
        let running = car.expect(MODULE_STATUS).await;
        assert_eq!(
            running.body,
            proto::module_status(proto::MUSIC_MODULE, proto::MUSIC_RUNNING)
        );

        sink.media(Media::Pcm {
            timestamp_ms: 1234,
            data: vec![0x11, 0x22, 0x33, 0x44],
        });
        let sound = car.expect(MEDIA_DATA).await;
        assert_eq!(sound.body, vec![0x11, 0x22, 0x33, 0x44]);
        assert_eq!(sound.timestamp_ms, Some(1_234));

        // The next track opens a stream of its own, in the format the car is
        // already holding: nothing to say, and the sound goes on.
        sink.media(Media::Format {
            rate: 44_100,
            channels: 2,
        });
        sink.media(Media::Pcm {
            timestamp_ms: 1300,
            data: vec![0x55, 0x66],
        });
        assert_eq!(car.expect(MEDIA_DATA).await.body, vec![0x55, 0x66]);

        // A call is one of the car's own channels and never reaches this
        // queue, so what is left on it is the music, going on.
        sink.media(Media::Pcm {
            timestamp_ms: 1500,
            data: vec![0x88],
        });
        assert_eq!(car.expect(MEDIA_DATA).await.body, vec![0x88]);

        // The phone stopped playing, and the car is told rather than left
        // holding a player open over nothing.
        sink.media(Media::Ended);
        car.expect(MEDIA_STOP).await;

        // A stream that opens again after the silence is another start, and
        // is given everything a start is given — the module told again with
        // it, because the module the car has was told for the song before.
        sink.media(Media::Format {
            rate: 48_000,
            channels: 2,
        });
        let init = car.expect(MEDIA_INIT).await;
        assert_eq!(init.body, proto::media_init(48_000, 2));
        car.expect(MEDIA_STOP).await;
        car.expect(MEDIA_INIT).await;
        car.expect(MODULE_STATUS).await;
        car.expect(MODULE_STATUS).await;
        car.expect_silence(Duration::from_millis(200)).await;
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The prompt goes out on the car's channel for speech, not through the
/// music's: a player set up with the format its first frame arrives in, the
/// frames themselves, and an end that leaves the music's channel alone.
#[tokio::test]
async fn the_prompt_is_announced_and_ended_on_its_own_channel() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // The stream opens. A player set up over silence is one the car
        // holds open with nothing in it, so nothing is said yet.
        sink.navi(Navi::Format {
            rate: 16_000,
            channels: 1,
        });
        car.expect_silence(Duration::from_millis(200)).await;

        // The first frame says both things: what the samples are, and then
        // the samples.
        sink.navi(Navi::Pcm {
            timestamp_ms: 2000,
            data: vec![0xaa, 0xbb],
        });
        let init = car.expect(NAVI_TTS_INIT).await;
        assert_eq!(init.body, proto::media_init(16_000, 1));
        let said = car.expect(NAVI_TTS_DATA).await;
        assert_eq!(said.body, vec![0xaa, 0xbb]);
        assert_eq!(said.timestamp_ms, Some(2_000));

        // The next frame is more of the same player, and says nothing about
        // the format.
        sink.navi(Navi::Pcm {
            timestamp_ms: 2020,
            data: vec![0xcc],
        });
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, vec![0xcc]);

        // The phone says the prompt is over.
        sink.navi(Navi::Ended);
        car.expect(NAVI_TTS_END).await;
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A call and the assistant share one channel, and it is the only one that
/// runs both ways: the format its stream opens in, the frames themselves,
/// the car told to record for as long as the channel is open, and the
/// microphone handed back up the same channel.
///
/// The order is the phone's own: the recording is asked for before the
/// player, because the microphone and the stream are one thing.
#[tokio::test]
async fn the_voice_channel_carries_speech_down_and_the_microphone_back_up() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();
    let mic = Mic::new();

    let car_mic = mic.clone();
    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // A speech stream opens: the car starts recording, is told the voice
        // module is the one making the noise — twice, on both channels a car
        // of this number reads it from — and then gets the format.
        sink.voice(Voice::Format {
            rate: 16_000,
            channels: 1,
        });
        car.expect(MIC_RECOG_START).await;
        let spoken = car.expect(VR_MODULE_STATUS).await;
        assert_eq!(
            spoken.body,
            proto::module_status(proto::VR_MODULE, proto::VR_RUNNING)
        );
        let status = car.expect(MODULE_STATUS).await;
        assert_eq!(
            status.body,
            proto::module_status(proto::VR_MODULE, proto::VR_RUNNING)
        );
        let init = car.expect(VR_INIT).await;
        assert_eq!(init.body, proto::media_init(16_000, 1));

        // The samples follow on the player just opened.
        sink.voice(Voice::Pcm {
            timestamp_ms: 7_000,
            data: vec![0xaa, 0xbb],
        });
        let said = car.expect(VR_DATA).await;
        assert_eq!(said.body, vec![0xaa, 0xbb]);
        assert_eq!(said.timestamp_ms, Some(7_000));

        // What the car hears comes back up the same channel.
        car.send(VR_MIC_DATA, &[0x01, 0x02, 0x03, 0x04]).await;
        assert_eq!(car_mic.next_block().await, vec![0x01, 0x02, 0x03, 0x04]);

        // And when the phone is done it closes the stream, which stops the
        // recording and puts the module back to idle.
        sink.voice(Voice::Ended);
        car.expect(VR_STOP).await;
        car.expect(MIC_RECORD_END).await;
        let spoken = car.expect(VR_MODULE_STATUS).await;
        assert_eq!(
            spoken.body,
            proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
        );
        let status = car.expect(MODULE_STATUS).await;
        assert_eq!(
            status.body,
            proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)
        );
    });

    let watched = Watched::default();
    let ports = Ports {
        voice: mic.clone(),
        ..ports(
            outlet.clone(),
            &watched,
            home(),
            Arc::new(Report::new()),
            no_location(),
        )
    };
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// Every request is announced, including one that arrives in the format the
/// last one used. The recording ends with the player, so a request that says
/// nothing is one the car never records for — and Siri, waiting for the car's
/// microphone, then waits for ever, with nothing in the log to say so.
#[tokio::test]
async fn a_second_request_in_the_same_format_starts_the_recording_again() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // Two requests at one format, one after the other — which is what a
        // driver pressing the voice key twice is.
        for round in 0..2 {
            sink.voice(Voice::Format {
                rate: 16_000,
                channels: 1,
            });
            car.expect(MIC_RECOG_START).await;
            car.expect(VR_MODULE_STATUS).await;
            car.expect(MODULE_STATUS).await;
            let init = car.expect(VR_INIT).await;
            assert_eq!(init.body, proto::media_init(16_000, 1), "round {round}");

            sink.voice(Voice::Ended);
            car.expect(VR_STOP).await;
            car.expect(MIC_RECORD_END).await;
            car.expect(VR_MODULE_STATUS).await;
            car.expect(MODULE_STATUS).await;
        }
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The phone often leaves a prompt's stream open after the last word, and a
/// head unit that took the channel up keeps the music down until it is told
/// the prompt is over. So silence ends it — once, and no more.
#[tokio::test]
async fn a_prompt_that_goes_quiet_is_ended_for_it() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        sink.navi(Navi::Format {
            rate: 16_000,
            channels: 1,
        });
        sink.navi(Navi::Pcm {
            timestamp_ms: 3000,
            data: vec![0x01],
        });
        car.expect(NAVI_TTS_INIT).await;
        car.expect(NAVI_TTS_DATA).await;

        // Nothing more is said, and the phone does not close the stream. The
        // end arrives anyway, inside the deadline the test allows for it.
        car.expect(NAVI_TTS_END).await;
        // And it arrives once: a second one would be closing a player the
        // car no longer has.
        car.expect_silence(TTS_IDLE * 2).await;

        // The same stream speaking again is a new player, announced with the
        // format it was last given.
        sink.navi(Navi::Pcm {
            timestamp_ms: 4000,
            data: vec![0x02],
        });
        assert_eq!(
            car.expect(NAVI_TTS_INIT).await.body,
            proto::media_init(16_000, 1)
        );
        assert_eq!(car.expect(NAVI_TTS_DATA).await.body, vec![0x02]);
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The panel is told the song, not the phone's way of describing it: what
/// arrives as one attribute per update goes out as one message per change,
/// with the cover art joined onto the song it belongs to when it lands.
#[tokio::test]
async fn the_cars_panel_is_told_the_song_that_is_playing() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // The phone names the song, and nothing else about it yet.
        sink.playing(NowPlaying::Track(Track {
            song: Some("Reeperbahn".into()),
            ..Track::default()
        }));
        let named = car.expect(MEDIA_INFO).await;
        assert_eq!(
            named.body,
            rebuilt(
                &named.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    ..Track::default()
                },
                no_cover()
            )
        );

        // Then the artist, which is the same song described further.
        sink.playing(NowPlaying::Track(Track {
            artist: Some("Hamburg".into()),
            ..Track::default()
        }));
        let described = car.expect(MEDIA_INFO).await;
        assert_eq!(
            described.body,
            rebuilt(
                &described.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    artist: Some("Hamburg".into()),
                    ..Track::default()
                },
                no_cover()
            )
        );

        // The cover arrives as a file of its own, after the song it is of.
        sink.playing(NowPlaying::Artwork(vec![0xff, 0xd8, 0xff]));
        let covered = car.expect(MEDIA_INFO).await;
        assert_eq!(
            covered.body,
            rebuilt(
                &covered.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    artist: Some("Hamburg".into()),
                    ..Track::default()
                },
                &[0xff, 0xd8, 0xff]
            )
        );

        // The same song again is not worth a fourth message.
        for _ in 0..2 {
            sink.playing(NowPlaying::Track(Track {
                song: Some("Reeperbahn".into()),
                ..Track::default()
            }));
        }
        car.expect_silence(Duration::from_millis(300)).await;
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A pause and a resume, and what a start is. The stream opening is a start:
/// the module idle and then running, the player set up, put down and set up
/// again. A pause is the media channel's own message and nothing else, and a
/// resume is that message followed by the whole of a start — a player the
/// car put down for the pause is given back the way it was given. A reading
/// that repeats the state is nothing at all.
#[tokio::test]
async fn the_car_is_told_when_the_song_stops_and_starts() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // The stream opens: the song has started, and the car is told so.
        sink.media(Media::Format {
            rate: 44_100,
            channels: 2,
        });
        car.expect(MEDIA_INIT).await;
        car.expect(MEDIA_STOP).await;
        car.expect(MEDIA_INIT).await;
        car.expect(MODULE_STATUS).await;
        car.expect(MODULE_STATUS).await;

        // The song is already playing when the phone first says where it
        // is: the song starting is not a resume, and the module was told
        // before the first sample went out.
        sink.playing(NowPlaying::Position(Position {
            elapsed_ms: 0,
            playing: Some(true),
        }));
        car.expect_silence(Duration::from_millis(200)).await;

        // Paused: the media channel is told, and the module is left alone —
        // it is still the one the song on the panel is from.
        sink.playing(NowPlaying::Position(Position {
            elapsed_ms: 42_000,
            playing: Some(false),
        }));
        car.expect(MEDIA_PAUSE).await;
        car.expect_silence(Duration::from_millis(200)).await;

        // And playing again is a resume: the message that says so, and then
        // everything a start is given, in the order a start gives it.
        sink.playing(NowPlaying::Position(Position {
            elapsed_ms: 42_000,
            playing: Some(true),
        }));
        car.expect(MEDIA_RESUME_PLAY).await;
        let init = car.expect(MEDIA_INIT).await;
        assert_eq!(init.body, proto::media_init(44_100, 2));
        car.expect(MEDIA_STOP).await;
        car.expect(MEDIA_INIT).await;
        let idle = car.expect(MODULE_STATUS).await;
        assert_eq!(
            idle.body,
            proto::module_status(proto::MUSIC_MODULE, proto::MUSIC_IDLE)
        );
        let running = car.expect(MODULE_STATUS).await;
        assert_eq!(
            running.body,
            proto::module_status(proto::MUSIC_MODULE, proto::MUSIC_RUNNING)
        );

        // A reading that says where the song is without saying whether it
        // moved is not a change of play state either.
        sink.playing(NowPlaying::Position(Position {
            elapsed_ms: 43_000,
            playing: None,
        }));
        car.expect_silence(Duration::from_millis(300)).await;
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A cover that arrives before the song it belongs to is kept for it, not
/// thrown away when the song turns up.
#[tokio::test]
async fn a_cover_that_arrives_before_the_song_is_kept_for_it() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // The cover arrives first, with no song to attach it to yet.
        sink.playing(NowPlaying::Artwork(vec![0xff, 0xd8, 0xff]));
        car.expect_silence(Duration::from_millis(300)).await;

        // Then the song: the cover is still there, and the message carries
        // both.
        sink.playing(NowPlaying::Track(Track {
            song: Some("Reeperbahn".into()),
            ..Track::default()
        }));
        let covered = car.expect(MEDIA_INFO).await;
        assert_eq!(
            covered.body,
            rebuilt(
                &covered.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    ..Track::default()
                },
                &[0xff, 0xd8, 0xff]
            )
        );
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A title that changes without a length is not another song but the same
/// one, renamed: an app that puts its lyrics in the title sends one per
/// line, and none of them is a song of its own. The cover stays, because
/// the song it belongs to has not gone anywhere.
#[tokio::test]
async fn a_line_of_lyrics_keeps_the_cover() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        let reeperbahn = Track {
            song: Some("Reeperbahn".into()),
            artist: Some("Hamburg".into()),
            album: Some("Beatles".into()),
            duration_s: Some(180),
            ..Track::default()
        };

        sink.playing(NowPlaying::Track(reeperbahn.clone()));
        car.expect(MEDIA_INFO).await;
        sink.playing(NowPlaying::Artwork(vec![0xff, 0xd8]));
        let covered = car.expect(MEDIA_INFO).await;
        assert_eq!(
            covered.body,
            rebuilt(&covered.body, &reeperbahn, &[0xff, 0xd8])
        );

        // The next line of the lyrics: a title, and nothing else said.
        sink.playing(NowPlaying::Track(Track {
            song: Some("Reeperbahn — line two".into()),
            ..Track::default()
        }));
        let told = car.expect(MEDIA_INFO).await;
        let renamed = Track {
            song: Some("Reeperbahn — line two".into()),
            ..reeperbahn.clone()
        };
        assert_eq!(told.body, rebuilt(&told.body, &renamed, &[0xff, 0xd8]));
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A file transfer that carried nothing is the phone saying the song has no
/// picture. It is kept as the cover that is held, so the one before it goes
/// down with it — and the message that follows carries the field empty,
/// which is what a phone with no cover of its own sends.
#[tokio::test]
async fn an_empty_cover_puts_the_last_one_down() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let song = Track {
        song: Some("Reeperbahn".into()),
        ..Track::default()
    };

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        sink.playing(NowPlaying::Track(song.clone()));
        car.expect(MEDIA_INFO).await;

        // A picture, which the car is given.
        let art = vec![0xff, 0xd8, 0xff];
        sink.playing(NowPlaying::Artwork(art.clone()));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(told.body, rebuilt(&told.body, &song, &art));

        // And the phone saying there is none takes it back.
        sink.playing(NowPlaying::Artwork(Vec::new()));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(told.body, rebuilt(&told.body, &song, no_cover()));
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A length is what says a song has started, and the cover that is held
/// belongs to the one before it. A file transfer names no song, so the new
/// one is sent with no cover rather than wearing the last one's — and the
/// page is given the same nothing the car is.
#[tokio::test]
async fn a_song_with_a_length_puts_the_last_cover_down() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let first = Track {
        song: Some("Reeperbahn".into()),
        ..Track::default()
    };
    let next = Track {
        song: Some("So What".into()),
        duration_s: Some(545),
        ..Track::default()
    };

    let status = Arc::new(Report::new());
    let page = status.clone();
    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        sink.playing(NowPlaying::Track(first.clone()));
        car.expect(MEDIA_INFO).await;

        let art = vec![0xff, 0xd8, 0xff];
        sink.playing(NowPlaying::Artwork(art.clone()));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(told.body, rebuilt(&told.body, &first, &art));
        assert!(page.artwork().is_some(), "the page has the picture");

        // The next song announces itself with its length.
        sink.playing(NowPlaying::Track(next.clone()));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(told.body, rebuilt(&told.body, &next, no_cover()));
        assert!(
            page.artwork().is_none(),
            "and the page is given nothing to draw"
        );

        // Its own picture then goes out with it, as any cover does.
        sink.playing(NowPlaying::Artwork(vec![0x89, 0x50]));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(told.body, rebuilt(&told.body, &next, &[0x89, 0x50]));
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        status.clone(),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The app the phone is playing from is not a song. It arrives with every
/// change of play state, and a panel told an app name and nothing else is
/// worse than one the car never updated.
#[tokio::test]
async fn the_play_state_on_its_own_is_not_a_song() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        sink.playing(NowPlaying::Track(Track {
            source: Some("Music".into()),
            ..Track::default()
        }));
        car.expect_silence(Duration::from_millis(300)).await;

        // And the song that follows carries the app with it.
        sink.playing(NowPlaying::Track(Track {
            song: Some("Reeperbahn".into()),
            ..Track::default()
        }));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(
            told.body,
            rebuilt(
                &told.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    ..Track::default()
                },
                no_cover()
            )
        );
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The phone describes a song one attribute at a time, and each of those is
/// sent as it arrives: the car's message is the whole song, so the panel is
/// told the song as it stands rather than waiting for the phone to finish
/// describing it. It redraws once per attribute, which is what the phone's
/// own panel does with the same messages.
#[tokio::test]
async fn every_word_from_the_phone_goes_out_at_once() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // The title, and nothing else yet.
        sink.playing(NowPlaying::Track(Track {
            song: Some("Reeperbahn".into()),
            ..Track::default()
        }));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(
            told.body,
            rebuilt(
                &told.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    ..Track::default()
                },
                no_cover()
            )
        );

        // The artist, which goes out with the title already known.
        sink.playing(NowPlaying::Track(Track {
            artist: Some("Hamburg".into()),
            ..Track::default()
        }));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(
            told.body,
            rebuilt(
                &told.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    artist: Some("Hamburg".into()),
                    ..Track::default()
                },
                no_cover()
            )
        );

        // And the album, which is the last of it.
        sink.playing(NowPlaying::Track(Track {
            album: Some("Stadt".into()),
            ..Track::default()
        }));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(
            told.body,
            rebuilt(
                &told.body,
                &Track {
                    song: Some("Reeperbahn".into()),
                    artist: Some("Hamburg".into()),
                    album: Some("Stadt".into()),
                    ..Track::default()
                },
                no_cover()
            )
        );
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A cover the car's message cannot carry is left out, and the song is not:
/// the panel loses the picture, not the song.
#[tokio::test]
async fn a_cover_too_large_for_the_cars_message_is_left_out() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        let track = Track {
            song: Some("Reeperbahn".into()),
            ..Track::default()
        };

        // One byte past what the message may carry.
        sink.playing(NowPlaying::Artwork(vec![0xff; proto::MAX_ARTWORK + 1]));
        sink.playing(NowPlaying::Track(track.clone()));
        let told = car.expect(MEDIA_INFO).await;
        assert_eq!(told.body, rebuilt(&told.body, &track, no_cover()));

        // And one that fits exactly is the car's to draw.
        let fits = vec![0x89; proto::MAX_ARTWORK];
        sink.playing(NowPlaying::Artwork(fits.clone()));
        let covered = car.expect(MEDIA_INFO).await;
        assert_eq!(covered.body, rebuilt(&covered.body, &track, &fits));
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A body past what its channel allows is dropped rather than written. The
/// car refuses such a message, and a refused length leaves the channel
/// waiting for bytes that will never come: one lost message is the cheaper
/// of the two.
#[tokio::test]
async fn a_message_larger_than_its_channel_allows_is_dropped() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let outlet = Arc::new(Outlet::new());
    let sink = outlet.sink();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        sink.media(Media::Format {
            rate: 48_000,
            channels: 2,
        });
        car.expect(MEDIA_INIT).await;
        car.expect(MEDIA_STOP).await;
        car.expect(MEDIA_INIT).await;
        car.expect(MODULE_STATUS).await;
        car.expect(MODULE_STATUS).await;

        // One byte past the media channel's body cap.
        sink.media(Media::Pcm {
            timestamp_ms: 1000,
            data: vec![0x11; 100 * 1024 + 1],
        });
        car.expect_silence(Duration::from_millis(300)).await;

        // And the channel is still there, with nothing left over on it.
        sink.media(Media::Pcm {
            timestamp_ms: 1100,
            data: vec![0x22],
        });
        let sound = car.expect(MEDIA_DATA).await;
        assert_eq!(sound.body, vec![0x22]);
        assert_eq!(sound.timestamp_ms, Some(1_100));
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The car's question is about what this device can do, and nothing here
/// produces what it is asking about: every module is answered for, and the
/// answer is the same for all of them.
#[tokio::test]
async fn the_cars_question_about_what_this_device_can_provide_is_answered() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;

        // The two the guide names, in the order it names them: the simple
        // guidance and the assistant guide.
        let answer = car.ask(&[0, 1]).await;
        assert_eq!(
            answer.body,
            proto::data_subscribe_done(&[(0, false), (1, false)])
        );

        // And a module neither side has a name for is not one to claim
        // either.
        let answer = car.ask(&[7]).await;
        assert_eq!(answer.body, proto::data_subscribe_done(&[(7, false)]));
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A speed as the car reports it: the number on its own, which is what a car
/// that leaves the optional stamp out sends.
fn speed(speed: i32) -> Vec<u8> {
    let mut body = Vec::new();
    proto::put_int(&mut body, 1, speed);
    body
}

/// The stamp a report carries is the only moment it is true at, and it is
/// read at the clock this is operated on rather than at UTC.
#[test]
fn the_cars_stamp_is_read_as_utc_plus_eight() {
    assert_eq!(clock(1_792_497_600_000), "2026-10-20T20:00:00+08:00");
    // An evening in UTC is the next morning here, so the date follows the
    // hour rather than the other way round.
    assert_eq!(clock(1_761_065_637_000), "2025-10-22T00:53:57+08:00");
    // The same at the end of a month and of a year.
    assert_eq!(clock(1_793_476_800_000), "2026-11-01T04:00:00+08:00");
    assert_eq!(clock(1_798_747_200_000), "2027-01-01T04:00:00+08:00");
    // A leap day is a date like any other.
    assert_eq!(clock(1_709_164_800_000), "2024-02-29T08:00:00+08:00");
    // And no stamp at all is said to be nothing rather than 1970.
    assert_eq!(clock(0), "none");
}

#[tokio::test]
async fn protocol_two_subscribes_and_accepts_reports_before_acknowledgement() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let status = Arc::new(Report::new());
    let reported = status.clone();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce_as("20062100", 2).await;

        // The HU can report position and speed before acknowledging the subscription.
        car.send(HU_CAR_GPS, &position()).await;
        car.send(HU_CAR_VELOCITY, &speed(37)).await;
        // A message the session answers, so that both are known to have been
        // read by the time the page is looked at.
        car.send(HU_GO_TO_FOREGROUND, &[]).await;
        car.expect(GO_TO_FOREGROUND_RESPONSE).await;

        let carlife = reported.json(serde_json::Value::Null).clone();
        assert_eq!(carlife["gps"]["latitude"], 30_317_880);
        assert_eq!(carlife["speed"], 37);
    });

    let watched = Watched::default();
    let ports = ports(quiet(), &watched, home(), status.clone(), no_location());
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// The car's position is asked for as soon as the car has said what it is,
/// and not when something starts being guided: the answer is a property of
/// the car, and the fix is worth having either way.
#[tokio::test]
async fn the_cars_position_is_asked_for_and_reported() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let status = Arc::new(Report::new());
    let reported = status.clone();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        // A car with a GPS in WGS84, and a speed it reports on its own.
        car.send(HU_CAR_DATA_SUBSCRIBE_DONE, &vehicle_list(&[(0, 1), (1, 0)]))
            .await;
        let start = car.expect(CAR_DATA_SUBSCRIBE_START).await;
        assert_eq!(
            start.body,
            proto::car_data_subscribe_start(proto::CAR_DATA_GPS, 1, 0)
        );
        // The speed is asked for as well, with the flag the car offered it
        // under — which for this module is nothing to do with coordinates.
        let start = car.expect(CAR_DATA_SUBSCRIBE_START).await;
        assert_eq!(
            start.body,
            proto::car_data_subscribe_start(proto::CAR_DATA_VELOCITY, 0, 0)
        );

        car.send(HU_CAR_GPS, &position()).await;
        // Two of the same speed in a row, which is what a stopped car sends:
        // the second one is read and says nothing new.
        car.send(HU_CAR_VELOCITY, &speed(0)).await;
        car.send(HU_CAR_VELOCITY, &speed(0)).await;
        // A message the session answers, so that the position is known to
        // have been read by the time the page is looked at.
        car.send(HU_GO_TO_FOREGROUND, &[]).await;
        car.expect(GO_TO_FOREGROUND_RESPONSE).await;

        let gps = reported.json(serde_json::Value::Null)["gps"].clone();
        assert_eq!(gps["antenna_state"], 1);
        assert_eq!(gps["latitude"], 30_317_880);
        assert_eq!(gps["longitude"], 120_128_094);
        assert_eq!(gps["height"], 456);
        assert_eq!(gps["speed"], 1234);
        assert_eq!(gps["heading"], 900);
        assert_eq!(gps["hor_pos_error"], 35);
        assert_eq!(gps["vert_pos_error"], 20);
        assert_eq!(gps["year"], 2026);
        assert_eq!(gps["second"], 57);
    });

    let watched = Watched::default();
    let ports = ports(quiet(), &watched, home(), status.clone(), no_location());
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    // A fix belongs to the car that reported it, so the page is not left
    // showing where the last one was.
    assert!(
        status.json(serde_json::Value::Null)["gps"].is_null(),
        "the position goes when the car does"
    );
    // The speed is the same kind of report and goes the same way.
    assert!(
        status.json(serde_json::Value::Null)["speed"].is_null(),
        "the speed goes with it"
    );
}

/// The page is not the fix's only reader: the phone takes the same position,
/// as the two sentences it reads a map from, through the iAP2 half's own
/// sending half — which is the one handed in here.
#[tokio::test]
async fn the_cars_position_is_handed_to_the_phone() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let location = Arc::new(WatchedLocation::default());

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        // A car whose GPS is in WGS84, so nothing about the fix is moved.
        car.send(HU_CAR_DATA_SUBSCRIBE_DONE, &vehicle_list(&[(0, 1)]))
            .await;
        car.expect(CAR_DATA_SUBSCRIBE_START).await;

        car.send(HU_CAR_GPS, &position()).await;
        // A message the session answers, so the fix is known to have been
        // read by the time the phone's half is looked at.
        car.send(HU_GO_TO_FOREGROUND, &[]).await;
        car.expect(GO_TO_FOREGROUND_RESPONSE).await;
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        location.clone(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    let said = location.said();
    assert!(said.starts_with("$GPGGA,"), "{said}");
    assert!(said.contains("\r\n$GPRMC,"), "{said}");
}

/// A car that loses its fix has not gone quiet, and the phone is not left to
/// work that out: without being told, it keeps using the last position it
/// was given for as long as it stays connected.
#[tokio::test]
async fn a_lost_fix_takes_the_position_back() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let location = Arc::new(WatchedLocation::default());

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        car.send(HU_CAR_DATA_SUBSCRIBE_DONE, &vehicle_list(&[(0, 1)]))
            .await;
        car.expect(CAR_DATA_SUBSCRIBE_START).await;

        car.send(HU_CAR_GPS, &position()).await;
        // The tunnel, or a garage: the receiver says it has nothing.
        car.send(HU_CAR_GPS, &position_with(-1)).await;
        car.send(HU_GO_TO_FOREGROUND, &[]).await;
        car.expect(GO_TO_FOREGROUND_RESPONSE).await;
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        location.clone(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    let said = location.said();
    assert!(said.contains(",0,00,"), "the fix quality is none: {said}");
    assert!(said.contains(",V,"), "and RMC says the same: {said}");
    assert!(
        !said.contains("3019.0728"),
        "and no position is left: {said}"
    );
}

/// The car drives off and the position goes with it: the phone is still
/// there, on a wireless link that outlives the car's.
#[tokio::test]
async fn the_position_goes_when_the_car_does() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let location = Arc::new(WatchedLocation::default());

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.introduce("20062100").await;
        car.send(HU_CAR_DATA_SUBSCRIBE_DONE, &vehicle_list(&[(0, 1)]))
            .await;
        car.expect(CAR_DATA_SUBSCRIBE_START).await;

        car.send(HU_CAR_GPS, &position()).await;
        // And then the cable: the pipe closes behind the fix.
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        location.clone(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    let said = location.said();
    assert!(
        said.contains(",0,00,"),
        "the position was taken back: {said}"
    );
    assert!(!said.contains("3019.0728"), "and none is left: {said}");
}

#[tokio::test]
async fn nothing_is_sent_on_the_video_channel_until_the_car_starts_it() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(asked()).await;
        // Long enough for a heartbeat to have arrived had one been coming.
        car.expect_silence(Duration::from_millis(500)).await;
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// A challenge with no key behind it is left alone rather than answered with
/// something the car would only reject, and the session carries on: the head
/// unit asks again every half minute and is skipped again. The absence is
/// passed in rather than looked for, so that the test says the same thing
/// whether or not the machine it runs on was built with a key.
#[tokio::test]
async fn a_challenge_with_no_key_behind_it_is_left_alone() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let status = Arc::new(Report::new());
    let reported = status.clone();

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        let mut challenge = Vec::new();
        proto::put_str(&mut challenge, 1, "A_B");
        car.send(HU_AUTHEN_REQUEST, &challenge).await;
        car.expect_silence(Duration::from_millis(500)).await;

        // Still there: the next question is answered as it would have been.
        car.introduce("20062100").await;
    });

    let watched = Watched::default();
    let ports = ports(quiet(), &watched, home(), reported.clone(), no_location());
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    assert_eq!(
        status.json(serde_json::Value::Null)["challenge_answered"],
        false,
        "the challenge is reported as asked and unanswered"
    );
}

#[tokio::test]
async fn a_frame_from_the_carplay_side_goes_out_as_it_arrives() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let outlet = Arc::new(Outlet::new());
    // The phone's screen stream is open before any of this: what is being
    // tested is a picture going through, and what the channel is fed while
    // it is closed is the program's business.
    outlet.sink().stream(true);

    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(asked()).await;
        car.start_the_encoder().await;
        let _ = started_tx.send(());
        let first = car.expect(VIDEO_DATA).await;
        assert_eq!(first.body, vec![0x00, 0x00, 0x00, 0x01, 0x41]);
        assert!(first.timestamp_ms.is_some());
    });

    // What the CarPlay side would push, once the car is ready for it. The
    // pause is not slack: the session has to have read START and marked the
    // encoder running, or the frame is dropped on arrival, the same way it
    // would be from a phone that sent one too early.
    let pushing_outlet = outlet.clone();
    let pushing = tokio::spawn(async move {
        let _ = started_rx.await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        pushing_outlet
            .sink()
            .video(vec![0x00, 0x00, 0x00, 0x01, 0x41], true);
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
    pushing.await.unwrap();
}

#[tokio::test]
async fn every_channel_is_given_back_when_the_session_ends() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);
    let outlet = Arc::new(Outlet::new());

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        car.handshake(asked()).await;
        // Dropping the pipe is the car going away.
    });

    let watched = Watched::default();
    let ports = ports(
        outlet.clone(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();

    // The next session after the car is plugged back in gets queues that
    // still work, which means the first ones were handed back rather than
    // dropped with the session.
    outlet
        .take_video()
        .expect("the video channel was handed back");
    outlet.return_video();
    let rx = outlet
        .take_media()
        .expect("the media channel was handed back");
    outlet.return_media(rx);
    let rx = outlet
        .take_playing()
        .expect("what the phone is playing was handed back");
    outlet.return_playing(rx);
}

#[tokio::test]
async fn a_panel_key_is_read_rather_than_dropped_on_the_floor() {
    let cfg = Machine::default();
    let (device, pipe) = tokio::io::duplex(64 * 1024);

    let car = tokio::spawn(async move {
        let mut car = Car { pipe };
        let mut key = Vec::new();
        proto::put_int(&mut key, 1, 0x14);
        car.send(TOUCH_HARD_KEY, &key).await;
        // Nothing answers it, so the session must simply carry on.
        car.expect_silence(Duration::from_millis(300)).await;
    });

    let watched = Watched::default();
    let ports = ports(
        quiet(),
        &watched,
        home(),
        Arc::new(Report::new()),
        no_location(),
    );
    run(device, &cfg, None, &ports)
        .await
        .expect("the session ends cleanly");
    car.await.unwrap();
}

/// Which of the car's keys a phone has a use for, and what each one means to
/// it. A `move` key is a direction and a `selector` key is a wheel tick.
#[test]
fn the_panel_keys_a_phone_has_a_use_for_are_the_ones_that_reach_it() {
    assert_eq!(command_for(KEY_MAIN), Some(Command::Home));
    assert_eq!(command_for(KEY_HOME), Some(Command::Home));
    assert_eq!(command_for(KEY_BACK), Some(Command::Back));
    assert_eq!(command_for(KEY_OK), Some(Command::Select));
    assert_eq!(command_for(KEY_MOVE_LEFT), Some(Command::Left));
    assert_eq!(command_for(KEY_MOVE_RIGHT), Some(Command::Right));
    assert_eq!(command_for(KEY_MOVE_UP), Some(Command::Up));
    assert_eq!(command_for(KEY_MOVE_DOWN), Some(Command::Down));
    assert_eq!(command_for(KEY_SELECTOR_NEXT), Some(Command::Wheel(1)));
    assert_eq!(command_for(KEY_SELECTOR_PREVIOUS), Some(Command::Wheel(-1)));
    assert_eq!(command_for(KEY_SEEK_SUB), Some(Command::Prev));
    assert_eq!(command_for(KEY_SEEK_ADD), Some(Command::Next));
    assert_eq!(command_for(KEY_MEDIA_START), Some(Command::Play));
    assert_eq!(command_for(KEY_MEDIA_STOP), Some(Command::Pause));
    assert_eq!(command_for(KEY_VR_START), Some(Command::Siri));

    assert_eq!(
        command_for(KEY_PHONE_CALL),
        Some(Command::Telephony(PHONE_HOOK_SWITCH))
    );
    assert_eq!(
        command_for(KEY_PHONE_END),
        Some(Command::Telephony(PHONE_DROP))
    );
    assert_eq!(command_for(KEY_MUTE), Some(Command::Telephony(PHONE_MUTE)));
}

/// The rest of the car's keys: its radio, its navigation, its own volume and
/// settings. They are the head unit's business, and a phone gets nothing.
#[test]
fn the_keys_that_are_the_cars_own_go_no_further() {
    for key in [
        0x04, 0x05, 0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x11, 0x12, 0x1D,
    ] {
        assert_eq!(command_for(key), None, "key {key:#04x}");
    }
}

/// Every press is a line, so a key that became something has to be named as
/// that: `action=none` is what a key nothing uses says, and it must not be
/// what a key the phone answers says.
#[test]
fn a_key_is_named_by_what_it_became() {
    for (key, said) in [
        (KEY_MAIN, "home"),
        (KEY_HOME, "home"),
        (KEY_BACK, "back"),
        (KEY_OK, "select"),
        (KEY_MOVE_LEFT, "left"),
        (KEY_MOVE_RIGHT, "right"),
        (KEY_MOVE_UP, "up"),
        (KEY_MOVE_DOWN, "down"),
        (KEY_SELECTOR_NEXT, "wheel_next"),
        (KEY_SELECTOR_PREVIOUS, "wheel_prev"),
        (KEY_SEEK_SUB, "prev"),
        (KEY_SEEK_ADD, "next"),
        (KEY_MEDIA_START, "play"),
        (KEY_MEDIA_STOP, "pause"),
        (KEY_VR_START, "siri"),
        (KEY_PHONE_CALL, "call"),
        (KEY_PHONE_END, "hang_up"),
        (KEY_MUTE, "mute"),
        (0x04, "none"),
    ] {
        assert_eq!(action_name(command_for(key)), said, "key {key:#04x}");
    }
}

mod transport;

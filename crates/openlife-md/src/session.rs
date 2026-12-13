//! One mobile-device session. The peer speaks first. Transport backends
//! supply complete messages, whether the channels share a pipe or not.
//!
//! The order of the messages, the ids and the field numbers all come from the
//! car's own library and the official guide; see the plan for the table and the
//! citations. One thing is deliberately incomplete:
//!
//! * **Touch and panel keys go one way.** They arrive on the sixth channel and
//!   are turned into the commands the CarPlay side already knows how to send;
//!   nothing comes back the other way.
//!
//! The car's authentication challenge is answered, and the car is judged in turn,
//! by `auth`; what that needs and what happens without it is documented there.

use openlife_proto::transport::{Multiplexed, Receiver, Sender, Transport};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use futures_util::{stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::channels::ChannelEntry;
use crate::gps;
use crate::link::Location;
use crate::machine::Machine;
use crate::outlet::{Frame, Video};
use crate::ports::Ports;
use crate::report::{Geometry, Physical, Report, Statistic};
use openlife_proto::auth;
use openlife_proto::media::{Media, Navi, Voice};
use openlife_proto::now_playing::{NowPlaying, Track};
use openlife_proto::press::{Command, TouchContact, PHONE_DROP, PHONE_HOOK_SWITCH, PHONE_MUTE};
use openlife_proto::{frame, names, proto};

// What the car sends, by name — the numbers are CarLifeVehicleLib's
// `EPackageHeadType`.
const HU_PROTOCOL_VERSION: u32 = 0x0001_8001;
const HU_INFO: u32 = 0x0001_8003;
const HU_VIDEO_ENCODER_INIT: u32 = 0x0001_8007;
const HU_VIDEO_ENCODER_START: u32 = 0x0001_8009;
const HU_VIDEO_ENCODER_PAUSE: u32 = 0x0001_800A;
const HU_VIDEO_ENCODER_RESET: u32 = 0x0001_800B;
const HU_VIDEO_ENCODER_FRAME_RATE_CHANGE: u32 = 0x0001_800C;
const HU_CAR_VELOCITY: u32 = 0x0001_800F;
const HU_CAR_GPS: u32 = 0x0001_8010;
const HU_GO_TO_FOREGROUND: u32 = 0x0001_8025;
const HU_STATISTIC_INFO: u32 = 0x0001_8027;
const HU_MODULE_CONTROL: u32 = 0x0001_8028;
const HU_CAR_DATA_SUBSCRIBE_DONE: u32 = 0x0001_8032;
const HU_DATA_SUBSCRIBE: u32 = 0x0001_8043;
const HU_DATA_SUBSCRIBE_START: u32 = 0x0001_8045;
const HU_DATA_SUBSCRIBE_STOP: u32 = 0x0001_8046;
const HU_AUTHEN_REQUEST: u32 = 0x0001_8048;
const HU_AUTHEN_RESULT: u32 = 0x0001_804A;
const HU_FEATURE_CONFIG_RESPONSE: u32 = 0x0001_8052;
const HU_ERROR_CODE: u32 = 0x0001_8055;

// What we send.
const GO_TO_DESKTOP: u32 = 0x0001_0021;
const MATCH_STATUS: u32 = 0x0001_0002;
const MD_INFO: u32 = 0x0001_0004;
const VIDEO_ENCODER_INIT_DONE: u32 = 0x0001_0008;
const VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE: u32 = 0x0001_000D;
const SCREEN_ON: u32 = 0x0001_0018;
const FOREGROUND: u32 = 0x0001_001B;
const MODULE_STATUS: u32 = 0x0001_0026;
const CAR_DATA_SUBSCRIBE: u32 = 0x0001_0031;
const CAR_DATA_SUBSCRIBE_START: u32 = 0x0001_0033;
const MEDIA_INFO: u32 = 0x0001_0035;
const MEDIA_PROGRESS_BAR: u32 = 0x0001_0036;
const DATA_SUBSCRIBE_DONE: u32 = 0x0001_0044;
const MD_AUTHEN_RESPONSE: u32 = 0x0001_0049;
const MD_AUTHEN_RESULT: u32 = 0x0001_004B;
const GO_TO_FOREGROUND_RESPONSE: u32 = 0x0001_004C;
const FEATURE_CONFIG_REQUEST: u32 = 0x0001_0051;
const VIDEO_DATA: u32 = 0x0002_0001;
const VIDEO_HEARTBEAT: u32 = 0x0002_0002;
const MEDIA_INIT: u32 = 0x0003_0001;
const MEDIA_STOP: u32 = 0x0003_0002;
const MEDIA_PAUSE: u32 = 0x0003_0003;
const MEDIA_RESUME_PLAY: u32 = 0x0003_0004;
const MEDIA_DATA: u32 = 0x0003_0006;

// The navigation prompt has a channel of its own, with the same three messages
// in the same order. See the guide's §10.4 and CarLifeVehicleLib's
// `CommonParams.java`.
const NAVI_TTS_INIT: u32 = 0x0004_0001;
const NAVI_TTS_END: u32 = 0x0004_0002;
const NAVI_TTS_DATA: u32 = 0x0004_0003;

// The voice channel is the one the car keeps for speech, and the only audio
// channel that runs both ways: what the assistant says comes down it, and the
// microphone goes back up it. See the guide's §10.5 and CarLifeVehicleLib's
// `EPackageHeadType` — the naming there is not consistent, so the numbers below
// are the authority rather than the names.
const VR_INIT: u32 = 0x0005_0002;
const VR_DATA: u32 = 0x0005_0003;
const VR_STOP: u32 = 0x0005_0004;
/// The voice module's state again, carried on the voice channel instead of the
/// command one. The phone's own app sends this one as well as `MODULE_STATUS`.
const VR_MODULE_STATUS: u32 = 0x0005_0005;
const VR_MIC_DATA: u32 = 0x0005_8001;
/// The car starts recording when it is told to and not before: it has no other
/// way to know that the phone wants its microphone.
const MIC_RECORD_END: u32 = 0x0001_0023;
const MIC_RECOG_START: u32 = 0x0001_0024;

const TOUCH_ACTION: u32 = 0x0006_8001;
const TOUCH_HARD_KEY: u32 = 0x0006_8008;

/// What a touch action means: the values of Android's `MotionEvent`, which is
/// what the car speaks. Only the release is told apart from the rest — a press
/// and a drag are the same thing to the phone.
const TOUCH_UP: i32 = 1;

/// The car's panel keys, `KEYCODE_*` in CarLifeVehicleLib. The last three are not
/// in that list: they are the reference head unit's own, for the three controls
/// the protocol has no key of its own for.
const KEY_HOME: i32 = 0x0000_0001;
const KEY_PHONE_CALL: i32 = 0x0000_0002;
const KEY_PHONE_END: i32 = 0x0000_0003;
const KEY_SELECTOR_NEXT: i32 = 0x0000_0006;
const KEY_SELECTOR_PREVIOUS: i32 = 0x0000_0007;
const KEY_BACK: i32 = 0x0000_000E;
const KEY_SEEK_SUB: i32 = 0x0000_000F;
const KEY_SEEK_ADD: i32 = 0x0000_0010;
const KEY_MUTE: i32 = 0x0000_0013;
const KEY_OK: i32 = 0x0000_0014;
const KEY_MOVE_LEFT: i32 = 0x0000_0015;
const KEY_MOVE_RIGHT: i32 = 0x0000_0016;
const KEY_MOVE_UP: i32 = 0x0000_0017;
const KEY_MOVE_DOWN: i32 = 0x0000_0018;
const KEY_MAIN: i32 = 0x0000_001E;
const KEY_MEDIA_START: i32 = 0x0000_001F;
const KEY_MEDIA_STOP: i32 = 0x0000_0020;
const KEY_VR_START: i32 = 0x0000_0021;

/// How often the video channel is touched when there is no picture to send. The
/// reference does the same whenever its own interface is not in the foreground.
const HEARTBEAT: Duration = Duration::from_secs(1);

/// How often the car is told where the song is. The phone's own app sends the
/// same message no more often than this, and a second is finer than the bar it
/// draws moves.
const PROGRESS_PERIOD: Duration = Duration::from_secs(1);

/// How long a car is given to say the first thing before the pipe is probed.
///
/// A head unit that speaks at all speaks within milliseconds of the pipe
/// opening — it is the car that opens the conversation — so this is only ever
/// reached by one that is not going to.
const PROBE_QUIET: Duration = Duration::from_secs(2);

/// How long the probe's write is waited on. A host that is reading the endpoint
/// takes it in one transfer; one that is not never does.
const PROBE_WAIT: Duration = Duration::from_secs(1);

/// How often the phone may be asked for a keyframe.
///
/// A car that restarts the encoder in quick succession would ask once per
/// restart, and every one of those is a request the phone answers by encoding a
/// picture that cannot be delivered either.
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);

/// How long silence on the navigation channel may last before the car is told
/// the prompt is over.
///
/// The phone does not always tear a prompt's stream down when it stops speaking,
/// and a head unit that took the channel up keeps the music down until it hears
/// `MSG_NAVI_TTS_END` — so silence is the only evidence there is that the end is
/// not coming. Long enough not to cut a sentence in two at the pause between two
/// of them, short enough that the music comes back before anyone wonders why it
/// stopped.
const TTS_IDLE: Duration = Duration::from_millis(700);

/// The frame rates the video channel agrees to.
///
/// The car names one and the phone is then asked to render at it, so the range is
/// not ours to narrow: there is nothing to scale and nothing to re-time, and a
/// car that asks for 60 and is answered with 30 gets half the picture rate its
/// own panel was built around. Sixty is the top of what a CarPlay encoder
/// produces and three is the bottom of what the reference counts as a rate.
const MIN_FPS: i32 = 3;
const MAX_FPS: i32 = 60;

/// The size a car that names none is served: 720p at 30, which is the shape a
/// car's decoder is surest of.
const FALLBACK: (i32, i32, i32) = (1280, 720, 30);

/// Run one session on a duplex stream carrying USB outer headers.
/// For a channel-aware backend such as TCP use [run_transport].
pub async fn run<S>(
    stream: S,
    settings: &Machine,
    auth: Option<auth::Signer>,
    ports: &Ports<'_>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    run_transport(Multiplexed(stream), settings, auth, ports).await
}

/// Serve one connection until EOF or error. Supply a new transport for each
/// reconnect. The caller owns all hardware policy, including the system clock.
pub async fn run_transport(
    transport: impl Transport,
    settings: &Machine,
    auth: Option<auth::Signer>,
    ports: &Ports<'_>,
) -> Result<()> {
    serve(transport, settings, auth, ports, None).await
}

pub(crate) async fn serve(
    transport: impl Transport,
    settings: &Machine,
    auth: Option<auth::Signer>,
    ports: &Ports<'_>,
    set_clock: Option<fn(u64)>,
) -> Result<()> {
    // A session is what drains the bridge, so it takes all four receiving halves
    // for as long as it runs: one channel carries pictures, two the phone's
    // sound — the music and the navigation prompt — and the last what the phone
    // is playing. The car unplugged and plugged back in is a new session and a
    // new call to this function, which is why the halves are given back on the
    // way out rather than dropped with everything else.
    // A panel that has just been plugged in has no song on it: what the last
    // session was showing belongs to a car that is no longer here, and the page
    // would otherwise go on showing it.
    ports.report.song_cleared();
    // Whether the phone has a screen stream open, which decides whether a
    // keyframe can be asked for at all. It is the sink's own state, watched
    // rather than copied: the stream opens and closes on the other side of the
    // bridge.
    //
    // The keyframe requests are the video queue's: it drops a picture when it
    // has no room for one, and what follows that picture cannot be decoded, so
    // the phone is asked for a new starting point. Watched rather than read
    // once, because the drops happen on the other side of the bridge too.
    let outlet = &ports.outlet;
    let video = outlet.take_video();
    if video.is_none() {
        tracing::warn!("carlife.video_source_taken action=heartbeat_only");
    }
    let phone_screen = video.as_ref().map(|_| outlet.streaming());
    let mut keyframes = video.as_ref().map(|_| outlet.keyframe_requests());
    let mut feeds = Feeds {
        outlet,
        media: video.as_ref().and_then(|_| outlet.take_media()),
        navi: video.as_ref().and_then(|_| outlet.take_navi()),
        voice: video.as_ref().and_then(|_| outlet.take_voice()),
        playing: video.as_ref().and_then(|_| outlet.take_playing()),
        video,
    };

    // Keep the in-progress read across select rounds. The session owns
    // both halves, so cancelling it releases the connection synchronously.
    let (reader, writer) = transport.split();
    let incoming = stream::try_unfold(reader, |mut reader| async move {
        reader.recv().await.map(|chunk| chunk.map(|c| (c, reader)))
    });
    tokio::pin!(incoming);

    let mut session = Session {
        writer,
        set_clock,
        settings,
        ports,
        car_channel: None,
        channel_touched: None,
        screen_in_force: None,
        channel_entry: ChannelEntry::default(),
        started_at: None,
        keyframe_asked: None,
        media_format: None,
        navi_format: None,
        navi_open: false,
        nav_deadline: None,
        voice_format: None,
        voice_open: false,
        mic_recording: false,
        track: Track::default(),
        art: None,
        // Nothing is known about where the song is until the phone says, and
        // the channel has carried nothing until the first sample goes out.
        playhead: None,
        progress_sent: None,
        media_streaming: false,
        // Built in beside the icon and the page, so the same key answers every
        // session — a car plugged out and back in finds what the first one did.
        auth,
        next_tick: Instant::now(),
        position_seen: false,
        last_fix: None,
        speed_seen: false,
        delivered: false,
        handed: None,
        // Nothing is assumed about the datum before the car has named one, and a
        // fix that arrives before it would not be subscribed to anyway.
        gcj02: false,
        car_version: None,
        location: ports.location.clone(),
        up: false,
        last_touch: None,
        phone_screen,
        status: ports.report.clone(),
    };

    // A car that has configured the pipe and then said nothing is either one
    // that never opened it or one that is waiting for this side to speak first,
    // and from here the two look the same: a read that waits for ever. One
    // frame tells them apart — see `probe` — and only where the car has been
    // quiet long enough that there is nothing else it could be doing.
    let probe_at = Instant::now() + PROBE_QUIET;
    let mut probed = false;

    // The panel's bar is on a schedule of its own: it is the media channel's
    // clock rather than the video one's, and a session whose picture is paused
    // still has a song playing behind the panel.
    let mut progress_at = Instant::now() + PROGRESS_PERIOD;

    loop {
        let deadline = session.next_tick;
        let prompt_idle = session.nav_deadline;
        tokio::select! {
            arriving = incoming.next() => match arriving {
                Some(Ok(chunk)) => session.handle(chunk).await?,
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(()),
            },
            // A picture from the CarPlay side, written straight through. It is
            // not put on the tick: the phone's encoder decides how often frames
            // come, and holding them back to a schedule of our own would only
            // add delay. The queue it came from keeps the newest pictures and
            // drops older ones to do it, so what arrives here is never stale.
            frame = recv_video(&mut feeds.video) => {
                session.send_video(frame).await?;
            },
            // A picture the queue had no room for went, so the ones behind it
            // cannot be decoded: the phone is asked to start again. The request
            // is what turns a burst of drops into one, and it is skipped when
            // there is no stream to ask on.
            _ = keyframe_requested(&mut keyframes) => session.request_keyframe().await,
            // The phone's sound, on the media channel. Written as it arrives,
            // like the pictures and for the same reason: the phone is what
            // decides when it plays.
            item = recv_media(&mut feeds.media) => match item {
                Some(item) => {
                    session.send_media(item).await?;
                }
                // The CarPlay side has gone; there is nothing left to play.
                None => feeds.media = None,
            },
            // The prompt, on the channel the car keeps for speech. Written as it
            // arrives for the same reason as the music, but the end of it is
            // also decided here: see `TTS_IDLE`.
            item = recv_navi(&mut feeds.navi) => match item {
                Some(item) => {
                    session.send_navi(item).await?;
                }
                // The CarPlay side has gone; there is nothing left to say.
                None => feeds.navi = None,
            },
            // The prompt has been quiet long enough that it is over. This is the
            // branch that puts the music back on a head unit that paused it.
            _ = prompt_idle_after(prompt_idle) => {
                session.close_navi().await?;
            },
            // The voice channel: what the assistant says, and what the other end
            // of a call says. Written as it arrives, like the three above —
            // there is no idle timeout, because silence in a call is silence.
            item = recv_voice(&mut feeds.voice) => match item {
                Some(item) => {
                    session.send_voice(item).await?;
                }
                // The CarPlay side has gone; there is nothing left to say.
                None => feeds.voice = None,
            },
            // What the phone is playing, on the command channel. Written as it
            // arrives, like the three above: the phone is what decides when the
            // song changes, and what the car is told is the whole of what is
            // known, so a message says only what the phone has said.
            said = recv_playing(&mut feeds.playing) => match said {
                Some(item) => {
                    session.send_playing(item).await?;
                }
                // The CarPlay side has gone; the panel keeps what it was last
                // told, which is the last song there was.
                None => feeds.playing = None,
            },
            // A tap on the phone's icon for us. The phone shows that icon in
            // place of the car's own interface, so the car is told to show it.
            _ = ports.home.notified() => {
                session.send(GO_TO_DESKTOP, &[]).await?;
            },
            // Only a tick moves the schedule forward, so a busy stream of
            // messages cannot starve the video channel.
            _ = tokio::time::sleep_until(deadline) => {
                session.tick().await?;
                session.next_tick = Instant::now() + HEARTBEAT;
            }
            // Where the song is, which the car's bar reads. Its own schedule
            // rather than the video tick's: the two channels are told different
            // things and either may be idle while the other is not.
            _ = tokio::time::sleep_until(progress_at) => {
                session.send_progress().await?;
                progress_at = Instant::now() + PROGRESS_PERIOD;
            }
            // Nothing from the car since the pipe opened, and the handshake
            // has not got as far as `up`. See `probe`.
            _ = tokio::time::sleep_until(probe_at), if !probed && !session.up => {
                probed = true;
                session.probe().await?;
            }
        }
    }
}

// Dropping a session future (for example on shutdown) must release the
// receivers too, so a reconnect can use the same Ports.
struct Feeds<'a> {
    outlet: &'a crate::outlet::Outlet,
    video: Option<Arc<Video>>,
    media: Option<mpsc::Receiver<Media>>,
    navi: Option<mpsc::Receiver<Navi>>,
    voice: Option<mpsc::Receiver<Voice>>,
    playing: Option<mpsc::Receiver<NowPlaying>>,
}

impl Drop for Feeds<'_> {
    fn drop(&mut self) {
        if self.video.is_some() {
            self.outlet.return_video();
        }
        if let Some(rx) = self.media.take() {
            self.outlet.return_media(rx);
        }
        if let Some(rx) = self.navi.take() {
            self.outlet.return_navi(rx);
        }
        if let Some(rx) = self.voice.take() {
            self.outlet.return_voice(rx);
        }
        if let Some(rx) = self.playing.take() {
            self.outlet.return_playing(rx);
        }
    }
}

impl<W: Sender> Drop for Session<'_, W> {
    fn drop(&mut self) {
        // The car has gone, and its position went with it: a phone still connected
        // to us would otherwise keep using the last place the car was.
        self.take_back_from_phone();
        if self.up {
            self.ports.delegate.session(false);
            tracing::info!("carlife.session_over action=close_carplay");
        }
        // A session that has ended is not one that is running, and the page has to
        // say so: an encoder left "running" after the car has gone is the one thing
        // on it that would be actively wrong rather than merely stale.
        self.status.with(|s| {
            s.carlife.session_up = false;
            s.carlife.encoding = false;
            // A fix belongs to the car it came from. Left behind, it would describe a
            // position this device no longer has any way of updating. The speed goes
            // with it, and for the same reason.
            s.carlife.gps = None;
            s.carlife.speed = None;
        });
    }
}

/// A point on a picture `(width, height)`, clamped: a point outside it is not on
/// it, and a phone given one outside the canvas has nowhere to put it.
fn clamped(x: i32, y: i32, (width, height): (u32, u32)) -> (u16, u16) {
    let width = width.max(1) as i32;
    let height = height.max(1) as i32;
    (x.clamp(0, width - 1) as u16, y.clamp(0, height - 1) as u16)
}

/// A panel key as one of the commands the CarPlay side sends, or nothing when the
/// key is the car's own business.
///
/// A head unit is full of keys a phone has no use for — its radio, its
/// navigation, its own volume — and those are not mistakes to report: they are the
/// car's, and they stop here. A `move` key is one of the four directions a phone
/// has; a `selector` key is the knob's wheel, one tick each way, which is a
/// scroll rather than a direction.
fn command_for(key: i32) -> Option<Command> {
    Some(match key {
        KEY_HOME | KEY_MAIN => Command::Home,
        KEY_BACK => Command::Back,
        KEY_OK => Command::Select,
        KEY_MOVE_LEFT => Command::Left,
        KEY_MOVE_RIGHT => Command::Right,
        KEY_MOVE_UP => Command::Up,
        KEY_MOVE_DOWN => Command::Down,
        KEY_SELECTOR_PREVIOUS => Command::Wheel(-1),
        KEY_SELECTOR_NEXT => Command::Wheel(1),
        KEY_SEEK_SUB => Command::Prev,
        KEY_SEEK_ADD => Command::Next,
        KEY_MEDIA_START => Command::Play,
        KEY_MEDIA_STOP => Command::Pause,
        KEY_VR_START => Command::Siri,
        KEY_PHONE_CALL => Command::Telephony(PHONE_HOOK_SWITCH),
        KEY_PHONE_END => Command::Telephony(PHONE_DROP),
        KEY_MUTE => Command::Telephony(PHONE_MUTE),
        _ => return None,
    })
}

/// What the car's `MSG_CMD_MODULE_CONTROL` asks the CarPlay side to do.
///
/// The media HID device carries play and pause and nothing else: a phone has no
/// way to be told to stop a navigation or an assistant. So the song is the one
/// module with a command behind it, and the rest are `None` — reported by the
/// caller rather than acted on.
fn command_for_control(control: proto::ModuleControl) -> Option<Command> {
    match (control.module, control.state) {
        (proto::MUSIC_MODULE, proto::MUSIC_IDLE) => Some(Command::Pause),
        (proto::MUSIC_MODULE, proto::MUSIC_RUNNING) => Some(Command::Play),
        _ => None,
    }
}

/// What a control or a panel key became, as the log names it.
fn action_name(command: Option<Command>) -> &'static str {
    match command {
        Some(Command::Play) => "play",
        Some(Command::Pause) => "pause",
        Some(Command::Next) => "next",
        Some(Command::Prev) => "prev",
        Some(Command::Home) => "home",
        Some(Command::Back) => "back",
        Some(Command::Select) => "select",
        Some(Command::Left) => "left",
        Some(Command::Right) => "right",
        Some(Command::Up) => "up",
        Some(Command::Down) => "down",
        Some(Command::Wheel(ticks)) if ticks < 0 => "wheel_prev",
        Some(Command::Wheel(_)) => "wheel_next",
        Some(Command::Siri) => "siri",
        Some(Command::Telephony(PHONE_HOOK_SWITCH)) => "call",
        Some(Command::Telephony(PHONE_DROP)) => "hang_up",
        Some(Command::Telephony(PHONE_MUTE)) => "mute",
        _ => "none",
    }
}

/// A list of CarLife data modules as indexed fields, `moduleID_0=0(turn_by_turn)`
/// and one more for each in the list.
///
/// The three messages of the family carry the same list, so one reader writes
/// them all.
fn listed(modules: &[i32]) -> String {
    let mut out = String::new();
    for (index, module) in modules.iter().enumerate() {
        let _ = write!(
            out,
            " moduleID_{index}={module}({})",
            names::carlife_data(*module)
        );
    }
    out
}

/// The next picture from the CarPlay side, or never if there is no CarPlay
/// side. Waiting on a future that never resolves is what keeps the branch out of
/// the way without a second code path in the loop.
async fn recv_video(video: &mut Option<Arc<Video>>) -> Frame {
    match video {
        Some(video) => video.recv().await,
        None => std::future::pending().await,
    }
}

/// The same, for a request the video queue made when it had to drop a picture.
/// The counter is watched rather than the drops: two in one burst are one
/// request, and `request_keyframe` is what decides whether to act on it.
async fn keyframe_requested(requests: &mut Option<watch::Receiver<u64>>) {
    match requests {
        Some(requests) => match requests.changed().await {
            Ok(()) => {}
            // Nothing is left to ask through, which is the end of the program.
            Err(_) => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

/// The same, for the media channel.
async fn recv_media(media: &mut Option<mpsc::Receiver<Media>>) -> Option<Media> {
    match media {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The same, for the navigation channel.
async fn recv_navi(navi: &mut Option<mpsc::Receiver<Navi>>) -> Option<Navi> {
    match navi {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The same, for the voice channel.
async fn recv_voice(voice: &mut Option<mpsc::Receiver<Voice>>) -> Option<Voice> {
    match voice {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Waits for the moment a prompt that has gone quiet is taken as over, or never
/// when none is waiting — the same trick the three above use to keep a branch
/// in the loop without a second code path.
async fn prompt_idle_after(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The same, for what the phone is playing.
async fn recv_playing(playing: &mut Option<mpsc::Receiver<NowPlaying>>) -> Option<NowPlaying> {
    match playing {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Where in the song it is playing, and whether it is still moving through it.
///
/// The phone says a position when it says anything at all about playback, and
/// nothing between those moments; the car's bar is drawn from a position at a
/// moment of its own, so the two are kept together here.
#[derive(Clone, Copy)]
struct Playhead {
    /// Milliseconds into the song when the phone said so.
    elapsed: Duration,
    /// The moment that reading belongs to.
    at: Instant,
    /// Whether the song was playing then.
    moving: bool,
}

struct Session<'a, W: Sender> {
    set_clock: Option<fn(u64)>,
    writer: W,
    settings: &'a Machine,
    /// Everything the session needs from the program it runs in.
    ports: &'a Ports<'a>,
    /// The same number, kept here until the car has been told what a phone makes
    /// of it. The two are not the same moment: the number arrives with the
    /// statistics and the verdict goes out after `MD_INFO`, which is the order a
    /// phone sends them in.
    car_channel: Option<String>,
    /// When the video channel last carried anything at all. With pictures
    /// arriving on their own clock, this is what decides whether the heartbeat
    /// still has a job to do.
    channel_touched: Option<Instant>,
    /// The screen the channel carries, once the car has named one: what the file,
    /// the table and the car add up to, written here rather than kept beside the
    /// car's, so everything downstream reads one field.
    screen_in_force: Option<proto::VideoEncoderInfo>,
    /// What the channel table says about the screen behind this car's number,
    /// once that number has arrived: the size the phone is asked for, when the
    /// table preconfigures one. Nothing has been said yet, so nothing is assumed
    /// but the default.
    channel_entry: ChannelEntry,
    /// When the encoder started, which is what the video channel's timestamps
    /// are measured from.
    started_at: Option<Instant>,
    /// When the phone was last asked for a keyframe. Nothing is asked for while
    /// this is younger than `KEYFRAME_INTERVAL`.
    keyframe_asked: Option<Instant>,
    /// The format the car has been told the media channel's samples are in, once
    /// it has been told. A stream that opens with the same one is not worth a
    /// second message: nothing about it has changed.
    media_format: Option<(u32, u16)>,
    /// The same for the navigation channel, and kept past the end of a prompt:
    /// the next one announces its player again, and the format it announces is
    /// the one the phone last said, not one to be worked out twice.
    navi_format: Option<(u32, u16)>,
    /// Whether the car currently has a prompt player open, which is what
    /// `MSG_NAVI_TTS_END` closes. It goes out with the first frame of a prompt
    /// and with nothing else.
    navi_open: bool,
    /// When silence on the navigation channel is taken as the end of the prompt.
    /// `None` while no prompt player is open.
    nav_deadline: Option<Instant>,
    /// The format the car has been told the voice channel's samples are in. Only
    /// the downlink's format is announced: the microphone goes back up at a rate
    /// the car fixed and the phone agreed to separately.
    voice_format: Option<(u32, u16)>,
    /// Whether the car currently has a voice player open, which is what
    /// `MSG_VR_STOP` closes. Unlike a prompt there is no idle timeout: silence
    /// in a call is silence, not the end of one.
    voice_open: bool,
    /// Whether the car has been told to record. It is the last thing said about
    /// the microphone, and the reason the two messages that say it are sent once
    /// per change rather than once per block.
    mic_recording: bool,
    /// What the phone has said about the song that is playing, folded together.
    /// It describes one attribute per update and the car's message is the whole
    /// song, so this is what the two are reconciled through.
    track: Track,
    /// The cover art that belongs to `track`, once the phone has sent it. Held
    /// apart from the track because it arrives as a file of its own, after the
    /// update that named the song and names none itself.
    art: Option<Vec<u8>>,
    /// Where in the song it is playing, as of the moment the phone said so.
    playhead: Option<Playhead>,
    /// The position the car was last given, so a bar that has stopped moving is
    /// not told the same number every second.
    progress_sent: Option<u32>,
    /// Whether any of the phone's samples have reached the media channel. The
    /// first one is worth a line: the channel takes no reply, so a sample
    /// written is the only evidence this side has that the sound is on the wire.
    media_streaming: bool,
    /// The key the car's challenge is answered with, when one was built in.
    /// `None` is a session that cannot answer it, which is said out loud when the
    /// car asks.
    auth: Option<auth::Signer>,
    /// Whether the car has sent a position yet. The first one is worth a line at
    /// `info`, because it is the evidence that the subscription worked; every
    /// one after it belongs in `debug`, and only when it says something new.
    position_seen: bool,
    /// The last fix the car reported, with the clock fields cleared — see
    /// `untimed`. A parked car sends the same position over and over with only
    /// the timestamp moving, and that report is not worth a line.
    last_fix: Option<proto::CarGps>,
    /// Whether the car has sent a speed yet. The first one is worth a line at
    /// `info` for the same reason a position is: it is the evidence that the
    /// subscription worked.
    speed_seen: bool,
    /// Whether a position has been handed to the phone at all, which is the
    /// other half of that evidence: the car spoke, and the phone was told.
    delivered: bool,
    /// The last fix the phone was given, kept because a position has to be taken
    /// back as well as given: the phone holds it until it is told otherwise, and
    /// the sentences that take it back are stamped with the clock it came with.
    handed: Option<proto::CarGps>,
    /// Whether the car reports its coordinates in GCJ-02 rather than WGS84. The
    /// car names one of the two when it is asked to start reporting, and the
    /// phone's maps are in the datum the satellites are in.
    gcj02: bool,
    /// The protocol version the car named when it opened the session, major and
    /// then minor, as it sent them. The major number is what decides whether the
    /// car is asked which of its own data it can report: a car speaking 2 or
    /// below is not asked, because the question is not in that version. `None`
    /// is a car that has not named one, and it is left unasked for the same
    /// reason.
    car_version: Option<(i32, i32)>,
    /// The iAP2 side's sending half, shared with whichever session is up: a
    /// position only reaches the phone through it.
    location: Arc<dyn Location>,
    next_tick: Instant,
    up: bool,
    /// Where the finger was the last time the car said. A release has to name it
    /// — see `touch`.
    last_touch: Option<(u16, u16)>,
    /// Whether the phone's screen stream is open. `None` where there is no phone
    /// to wait for — a session fed from a file, or from nowhere.
    ///
    /// It is what decides whether a keyframe can be asked for at all: with no
    /// stream open there is nothing to ask, and a stream that opens later begins
    /// with a keyframe of its own.
    phone_screen: Option<watch::Receiver<bool>>,
    /// Where the status page reads this session from. Reported to and never
    /// read back: see `crate::web::status`.
    status: Arc<Report>,
}

/// Bytes as one run of lowercase hex, which is the shape a protobuf decoder is
/// fed and the shape a person reads a frame's head out of.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

impl<W: Sender> Session<'_, W> {
    /// The bytes of a frame this code could not read, as the one line that says
    /// so.
    ///
    /// Every other line says what the car meant in the protocol's own words.
    /// This one says what it sent instead, for a type with no arm of its own and
    /// for a channel nothing here reads, so that a message nobody has words for
    /// is still something to work from. Only the first few dozen bytes of it:
    /// enough to see where the head ends and the body starts, and a session that
    /// is running is one of sixty frames a second.
    fn unknown(&self, chunk: &frame::Chunk, service_type: Option<u32>, reason: &str) {
        const SHOWN: usize = 64;
        // The head is taken off when it parses, so that what the line calls the
        // body is what a decoder is fed rather than the header in front of it.
        let decoded = frame::decode(chunk.channel, &chunk.body);
        let body = decoded
            .as_ref()
            .map_or(&chunk.body[..], |message| &message.body[..]);
        let body = hex(&body[..body.len().min(SHOWN)]);
        match service_type {
            Some(service_type) => tracing::debug!(
                "carlife.msg.recv_unknown channel={} service_type={} bytes={} body={body} \
                 reason={reason}",
                chunk.channel,
                names::ServiceType(service_type),
                chunk.body.len()
            ),
            None => tracing::debug!(
                "carlife.msg.recv_unknown channel={} bytes={} body={body} reason={reason}",
                chunk.channel,
                chunk.body.len()
            ),
        }
    }

    /// One message from the car.
    async fn handle(&mut self, chunk: frame::Chunk) -> Result<()> {
        if !matches!(chunk.channel, frame::CMD | frame::VEHICLE) {
            self.other_channel(chunk).await;
            return Ok(());
        }
        let Some(message) = frame::decode(chunk.channel, &chunk.body) else {
            tracing::warn!(
                "carlife.command_dropped channel={} reason=decode_failed bytes={} body={}",
                chunk.channel,
                chunk.body.len(),
                hex(&chunk.body)
            );
            return Ok(());
        };
        if chunk.channel == frame::VEHICLE
            && !matches!(message.service_type, HU_CAR_GPS | HU_CAR_VELOCITY)
        {
            self.unknown(&chunk, Some(message.service_type), "unhandled_vehicle_data");
            return Ok(());
        }
        if !frame::from_car(message.service_type) {
            self.unknown(&chunk, Some(message.service_type), "direction_bit_clear");
            return Ok(());
        }

        match message.service_type {
            HU_PROTOCOL_VERSION => {
                let (major, minor) = proto::decode_protocol_version(&message.body);
                tracing::info!(
                    "carlife.msg.recv service_type={} majorVersion={major} minorVersion={minor}",
                    names::ServiceType(HU_PROTOCOL_VERSION)
                );
                self.status
                    .with(|s| s.carlife.protocol = Some((major, minor)));
                // Kept here rather than read back out of the page: what depends
                // on it is a message sent once, minutes before anything looks at
                // the page.
                self.car_version = Some((major, minor));
                let body = proto::protocol_version_match_status(proto::MATCH);
                self.send(MATCH_STATUS, &body).await?;
            }
            HU_INFO => {
                let info = proto::decode_hu_info(&message.body);
                tracing::info!(
                    "carlife.msg.recv service_type={} os={:?} manufacturer={:?} model={:?} \
                     release={:?} btaddress={:?} btname={:?}",
                    names::ServiceType(HU_INFO),
                    info.os,
                    info.manufacturer,
                    info.model,
                    info.release,
                    info.bt_address,
                    info.bt_name
                );
                // Everything a phone has to say about itself, in the order the
                // reference app says it: that it is in front, then what it is,
                // then that its screen is on. Nothing here depends on that
                // order, but it is the one a real phone was logged sending.
                self.send(FOREGROUND, &[]).await?;
                let body = proto::device_info(&proto::DeviceInfo {
                    os: "Android".into(),
                    brand: self.settings.name.clone(),
                    model: self.settings.name.clone(),
                    release: "10".into(),
                    sdk_int: 29,
                    bt_address: self.settings.bt_address.clone(),
                });
                self.send(MD_INFO, &body).await?;
                self.send(SCREEN_ON, &[]).await?;
                // The car's channel number, judged — now and not when it
                // arrived, because a phone answers the car's question about
                // itself before it says what it makes of the car.
                self.judge().await?;
                // The car will not configure anything until it is asked, and it
                // has a two-minute limit on sending the statistics it opened
                // with, so the two questions follow them as closely as they can:
                // its feature switches, and which of its own data it can report.
                // The second is asked whether or not a route ever starts — the
                // answer is a property of the car, and a fix is worth having
                // either way, but only from a car that speaks protocol 3: the
                // question is not in the version before it, and a car that
                // cannot read it is a car left waiting for something else. The
                // car names its version before it asks who is there, so the
                // answer is known by the time this is decided. A car that
                // reports its data without being asked is read all the same:
                // every arm of `handle` that takes a report stands on its own.
                self.send(FEATURE_CONFIG_REQUEST, &[]).await?;
                if self.car_version.is_some_and(|(major, _)| major > 2) {
                    self.send(CAR_DATA_SUBSCRIBE, &[]).await?;
                }
                // And the state of this device's own modules, which at this
                // point is all four of them idle.
                let body = proto::modules_at_rest();
                self.send(MODULE_STATUS, &body).await?;
                if !self.up {
                    self.up = true;
                    self.status.with(|s| s.carlife.session_up = true);
                    tracing::info!("carlife.session_up");
                    self.ports.delegate.session(true);
                }
            }
            HU_STATISTIC_INFO => {
                let info = proto::decode_statistic_info(&message.body);
                // `connect_time` is reported as-is: the field is an int32 and
                // neither the guide nor the head-unit library says in what unit.
                tracing::info!(
                    "carlife.msg.recv service_type={} cuid={:?} versionName={:?} \
                     versionCode={} channel={:?} connectCount={} connectSuccessCount={} \
                     connectTime={}",
                    names::ServiceType(HU_STATISTIC_INFO),
                    info.cuid,
                    info.version_name,
                    info.version_code,
                    info.channel,
                    info.connect_count,
                    info.connect_success_count,
                    info.connect_time
                );
                self.status.with(|s| {
                    s.carlife.statistic = Some(Statistic {
                        cuid: info.cuid.to_string(),
                        version_name: info.version_name.to_string(),
                        version_code: info.version_code,
                        channel: info.channel.to_string(),
                        connect_count: info.connect_count,
                        connect_success_count: info.connect_success_count,
                        connect_time: info.connect_time,
                    });
                });
                // `/info` is answered from this: the channel picks the icon and
                // the label the phone shows for us.
                self.ports.delegate.channel_id(Some(info.channel));
                // What the table says about this car's panel. The number arrives
                // here and nowhere else, so it is read here: the size is what
                // stands in for the one the car will name. Nothing is reported
                // from it — `INIT_DONE` is where the screen is settled, and it is
                // settled in one place.
                self.channel_entry = self.ports.delegate.channel_entry(Some(info.channel));
                if let Some(preset) = self.channel_entry.preset {
                    tracing::info!(
                        "carlife.panel_preset width={} height={} frameRate={} source=channel_map",
                        preset.width,
                        preset.height,
                        preset.fps
                    );
                }
                // The other half of the authentication is owed on this number,
                // but not here: the verdict goes out after `MD_INFO`, which is
                // where a phone answers the car's question about itself — see
                // `HU_INFO`. A car that introduced itself first is answered as
                // soon as its number arrives, so neither order leaves it
                // waiting.
                self.car_channel = Some(info.channel.to_string());
                if self.up {
                    self.judge().await?;
                }
            }
            HU_FEATURE_CONFIG_RESPONSE => {
                let configs = proto::decode_feature_configs(&message.body);
                // One line for the answer, with the car's own keys: the message
                // is a map, and a map read a key per line is a message nobody
                // can see the shape of.
                let mut said = format!(
                    "carlife.msg.recv service_type={} cnt={}",
                    names::ServiceType(HU_FEATURE_CONFIG_RESPONSE),
                    configs.len()
                );
                for (key, value) in &configs {
                    let _ = write!(said, " {key}={value}");
                }
                tracing::info!("{said}");
                self.status.with(|s| s.carlife.features = configs);
            }
            // The car's answer to the question asked as the session opened: the
            // modules it can report. Two of them are asked to start — the
            // position, which this bridge hands to the phone, and the speed,
            // which nothing here consumes. The other four are the phone's own
            // navigation's business and nothing here reads them.
            HU_CAR_DATA_SUBSCRIBE_DONE => {
                let offered = proto::decode_vehicle_infos(&message.body);
                // What is asked for back: the position when the car named a
                // datum this side can hand on, the speed whether or not it did —
                // nothing here consumes the speed, but a car that reports only
                // what it was asked for would send none at all, and this is the
                // ask a phone makes.
                let gps = offered
                    .iter()
                    .find(|info| info.module == proto::CAR_DATA_GPS);
                let asked = gps.map_or(true, |info| matches!(info.flag, 1 | 2));
                let mut said = format!(
                    "carlife.msg.recv service_type={} cnt={}",
                    names::ServiceType(HU_CAR_DATA_SUBSCRIBE_DONE),
                    offered.len()
                );
                for (index, info) in offered.iter().enumerate() {
                    let _ = write!(
                        said,
                        " moduleID_{index}={}({})",
                        info.module,
                        names::car_data(info.module)
                    );
                    // The flag is a coordinate system on the position module and
                    // an opaque one everywhere else, so it is only named there.
                    if info.module == proto::CAR_DATA_GPS {
                        let _ = write!(
                            said,
                            " flag_{index}={}({})",
                            info.flag,
                            names::coordinate_system(info.flag)
                        );
                    } else {
                        let _ = write!(said, " flag_{index}={}", info.flag);
                    }
                    let _ = write!(said, " frequency_{index}={}", info.frequency);
                }
                if asked {
                    tracing::info!("{said} action=subscribe");
                } else {
                    // A phone only takes a GPS module in one of the two datums it
                    // knows, so a car naming a third is not asked for the reports
                    // it would refuse anyway.
                    tracing::warn!("{said} action=none reason=coordinate_system");
                }
                // What every report after this one is in: 1 is WGS84, 2 is the
                // datum Chinese maps are drawn in.
                if let Some(info) = gps.filter(|info| matches!(info.flag, 1 | 2)) {
                    self.gcj02 = info.flag == 2;
                    let body = proto::car_data_subscribe_start(proto::CAR_DATA_GPS, info.flag, 0);
                    self.send(CAR_DATA_SUBSCRIBE_START, &body).await?;
                }
                // The speed's flag is not a coordinate system, so it is only
                // handed back as it came.
                if let Some(info) = offered
                    .iter()
                    .find(|info| info.module == proto::CAR_DATA_VELOCITY)
                {
                    let body =
                        proto::car_data_subscribe_start(proto::CAR_DATA_VELOCITY, info.flag, 0);
                    self.send(CAR_DATA_SUBSCRIBE_START, &body).await?;
                }
            }
            // The car's own speed, which it reports on its own clock rather than
            // on a request. Nothing here acts on the number, so it is a line only
            // when it is the first one; the stamp on it is the only real time
            // this board ever hears, so that is acted on — see `adopt_clock`.
            HU_CAR_VELOCITY => {
                let speed = proto::decode_car_speed(&message.body);
                self.status.with(|s| s.carlife.speed = Some(speed.speed));
                if !self.speed_seen {
                    self.speed_seen = true;
                    tracing::info!(
                        "carlife.msg.recv service_type={} speed={} timeStamp={}",
                        names::ServiceType(HU_CAR_VELOCITY),
                        speed.speed,
                        clock(speed.timestamp_ms)
                    );
                }
                if let Some(set_clock) = self.set_clock {
                    set_clock(speed.timestamp_ms);
                }
            }
            // The car's position, at the rate it reports at. Two consumers: the
            // page, and the phone, which takes a fix only as NMEA sentences and
            // only while it has asked for them.
            HU_CAR_GPS => {
                let fix = proto::decode_car_gps(&message.body);
                let latitude = f64::from(fix.latitude) / 1e6;
                let longitude = f64::from(fix.longitude) / 1e6;
                if !self.position_seen {
                    self.position_seen = true;
                    tracing::info!(
                        "carlife.msg.recv service_type={} antennaState={} latitude={latitude:.6} \
                         longitude={longitude:.6} timeStamp={}",
                        names::ServiceType(HU_CAR_GPS),
                        fix.antenna_state,
                        clock(fix.timestamp_ms)
                    );
                }
                let report = untimed(fix);
                if self.last_fix != Some(report) {
                    self.last_fix = Some(report);
                    tracing::debug!(
                        "carlife.msg.recv service_type={} antennaState={} latitude={latitude:.6} \
                         longitude={longitude:.6} height={} speed={} heading={} \
                         horPosError={} timeStamp={}",
                        names::ServiceType(HU_CAR_GPS),
                        fix.antenna_state,
                        fix.height,
                        fix.speed,
                        fix.heading,
                        fix.hor_pos_error,
                        clock(fix.timestamp_ms)
                    );
                }
                self.hand_to_phone(&fix);
                self.status.with(|s| s.carlife.gps = Some(fix));
            }
            HU_AUTHEN_REQUEST => {
                let challenge = proto::decode_authen_request(&message.body).unwrap_or_default();
                self.answer(challenge).await?;
            }
            HU_AUTHEN_RESULT => {
                // The car's own verdict on us, which it sends whether or not it
                // liked the answer. Nothing is owed back: the phone's verdict is
                // about the car and was sent with the statistics above.
                let passed = proto::decode_authen_result(&message.body).unwrap_or(false);
                self.status.with(|s| s.carlife.accepted = Some(passed));
                if passed {
                    tracing::info!(
                        "carlife.msg.recv service_type={} authenResult=true",
                        names::ServiceType(HU_AUTHEN_RESULT)
                    );
                } else if self.auth.is_none() {
                    // The answer to a challenge that was skipped, which is
                    // nothing the operator was not already told at startup.
                    tracing::debug!(
                        "carlife.msg.recv service_type={} authenResult=false reason=no_key",
                        names::ServiceType(HU_AUTHEN_RESULT)
                    );
                } else {
                    tracing::warn!(
                        "carlife.msg.recv service_type={} authenResult=false \
                         consequence=disconnect",
                        names::ServiceType(HU_AUTHEN_RESULT)
                    );
                }
            }
            HU_VIDEO_ENCODER_INIT => {
                let asked = proto::decode_video_encoder_info(&message.body);
                // What the car names, clamped into what this side can produce.
                let (fallback_width, fallback_height, fallback_fps) = FALLBACK;
                let named = proto::VideoEncoderInfo {
                    width: if asked.width > 0 {
                        asked.width
                    } else {
                        fallback_width
                    },
                    height: if asked.height > 0 {
                        asked.height
                    } else {
                        fallback_height
                    },
                    frame_rate: match asked.frame_rate {
                        MIN_FPS..=MAX_FPS => asked.frame_rate,
                        _ => fallback_fps,
                    },
                };
                // And what the channel carries, which is `INIT_DONE`'s answer:
                // the file's numbers where the page picked some, the table's
                // where it preconfigures this number, and the car's otherwise.
                let (in_force, size_source, rate_source) = self.screen_in_place_of(named);
                tracing::info!(
                    "carlife.msg.recv service_type={} width={} height={} frameRate={} \
                     served_width={} served_height={} served_frameRate={} source={} rate_source={}",
                    names::ServiceType(HU_VIDEO_ENCODER_INIT),
                    asked.width,
                    asked.height,
                    asked.frame_rate,
                    in_force.width,
                    in_force.height,
                    in_force.frame_rate,
                    size_source,
                    rate_source
                );
                self.screen_in_force = Some(in_force);
                // The panel is the car's, so its physical size is worked out
                // here, from the size the phone is actually asked for, the
                // diagonal the operator set and the percent it is scaled by:
                // the same number the CarPlay half reports to the phone.
                // Nothing in the protocol carries a size.
                let (width_mm, height_mm) = self
                    .settings
                    .physical
                    .millimetres(in_force.width as u32, in_force.height as u32);
                let physical = Physical {
                    width_mm,
                    height_mm,
                    scale: self.settings.physical.scale,
                };
                self.status.with(|s| {
                    s.carlife.requested = Some(Geometry {
                        width: asked.width,
                        height: asked.height,
                        fps: asked.frame_rate,
                    });
                    s.carlife.agreed = Some(Geometry {
                        width: in_force.width,
                        height: in_force.height,
                        fps: in_force.frame_rate,
                    });
                    s.carlife.physical = Some(physical);
                    s.carlife.frame_rate = Some(in_force.frame_rate);
                });
                let body = proto::video_encoder_info(in_force);
                self.send(VIDEO_ENCODER_INIT_DONE, &body).await?;
                // The channel is what the car decodes and what the phone draws,
                // so this is the size the other half is told: the two halves
                // meet here.
                self.ports.delegate.screen_named(
                    in_force.width as u32,
                    in_force.height as u32,
                    in_force.frame_rate as u32,
                );
            }
            HU_VIDEO_ENCODER_START => {
                tracing::info!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(HU_VIDEO_ENCODER_START)
                );
                let now = Instant::now();
                self.started_at = Some(now);
                self.status.with(|s| s.carlife.encoding = true);
                // From here the car is reading pictures, so a picture the queue
                // had no room for is one it wanted and did not get: the queue is
                // allowed to say so. Before this it is not — see `Video`.
                self.ports.outlet.encoding(true);
                // The start itself is what the car hears next, so the first
                // heartbeat is only owed if no picture arrives within a period.
                self.channel_touched = Some(now);
                self.next_tick = now;
                // And the phone says it is in front once more: the reference
                // phone's second `FOREGROUND` came with this message, in the same
                // millisecond the car started it.
                self.send(FOREGROUND, &[]).await?;
                // The car starts the encoder again when it comes back to the
                // interface, and whatever decodes from here is a new decoder
                // with no picture behind it. A keyframe is asked for so the
                // first thing it draws is a whole one. A session's first start
                // is not that case and costs nothing here: the phone has no
                // stream open yet, which is what `request_keyframe` checks.
                self.request_keyframe().await;
            }
            HU_VIDEO_ENCODER_PAUSE | HU_VIDEO_ENCODER_RESET => {
                tracing::info!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(message.service_type)
                );
                self.started_at = None;
                self.status.with(|s| s.carlife.encoding = false);
                // A paused car is not one to report a drop to: the pictures
                // arriving now are thrown away by `send_video` all the same.
                self.ports.outlet.encoding(false);
            }
            HU_VIDEO_ENCODER_FRAME_RATE_CHANGE => {
                let asked = proto::decode_frame_rate(&message.body).unwrap_or(0);
                // Only a car that nothing else has a rate for changes its own: the
                // file's rate and a preset's are what the phone renders at, and
                // another would leave the car pacing a picture it never sends.
                let fixed =
                    self.settings.screen.fps.is_some() || self.channel_entry.preset.is_some();
                let current = self.screen_in_force.map_or(30, |screen| screen.frame_rate);
                let accepted = match asked {
                    MIN_FPS..=MAX_FPS if !fixed => asked,
                    _ => current,
                };
                tracing::info!(
                    "carlife.msg.recv service_type={} frameRate={asked} served_frameRate={accepted}",
                    names::ServiceType(HU_VIDEO_ENCODER_FRAME_RATE_CHANGE)
                );
                if let Some(screen) = self.screen_in_force.as_mut() {
                    screen.frame_rate = accepted;
                }
                self.status.with(|s| {
                    if let Some(agreed) = s.carlife.agreed.as_mut() {
                        agreed.fps = accepted;
                    }
                    s.carlife.frame_rate = Some(accepted);
                });
                let body = proto::frame_rate(accepted);
                self.send(VIDEO_ENCODER_FRAME_RATE_CHANGE_DONE, &body)
                    .await?;
                // The size is unchanged, and the rate is the channel's pacing
                // rather than anything the phone produces, so the CarPlay side is
                // not told: it would cost a session for a number it ignores.
            }
            HU_GO_TO_FOREGROUND => {
                // There is no window here to bring forward, so the honest reply
                // is sent at once rather than after the five seconds the guide
                // gives a device that is actually switching.
                tracing::debug!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(HU_GO_TO_FOREGROUND)
                );
                self.send(GO_TO_FOREGROUND_RESPONSE, &[]).await?;
            }
            // The car asking whether this device can tell it about a route. The
            // answer is owed per module, and the car is the one that decides what
            // to do with it.
            HU_DATA_SUBSCRIBE => {
                let asked = proto::decode_data_subscribe(&message.body);
                tracing::info!(
                    "carlife.msg.recv service_type={} cnt={}{}",
                    names::ServiceType(HU_DATA_SUBSCRIBE),
                    asked.len(),
                    listed(&asked)
                );
                // Nothing here produces subscribed data, so the answer is the
                // same for every module the car asks about.
                let answer: Vec<(i32, bool)> =
                    asked.iter().map(|module| (*module, false)).collect();
                let body = proto::data_subscribe_done(&answer);
                self.send(DATA_SUBSCRIBE_DONE, &body).await?;
            }
            // And the car asking to be sent it, or to stop being sent it. There
            // is nothing to send either way, so the message is recorded and the
            // car is left with whatever it was drawing.
            HU_DATA_SUBSCRIBE_START | HU_DATA_SUBSCRIBE_STOP => {
                let asked = proto::decode_data_subscribe(&message.body);
                let wanted = message.service_type == HU_DATA_SUBSCRIBE_START;
                tracing::info!(
                    "carlife.msg.recv service_type={} cnt={}{} action={}",
                    names::ServiceType(message.service_type),
                    asked.len(),
                    listed(&asked),
                    if wanted { "subscribe" } else { "unsubscribe" }
                );
            }
            // The car taking the audio into its own hands: it asks for one of
            // the phone's modules to be stopped, paused or resumed. Only the song
            // has a CarPlay command behind it — the media HID device has play and
            // pause keys — so a navigation or an assistant the car wants stopped
            // is reported and left running rather than guessed at.
            HU_MODULE_CONTROL => {
                let control = proto::decode_module_control(&message.body);
                let command = command_for_control(control);
                tracing::info!(
                    "carlife.msg.recv service_type={} moduleID={}({}) statusID={}({}) action={}",
                    names::ServiceType(HU_MODULE_CONTROL),
                    control.module,
                    names::module(control.module),
                    control.state,
                    names::module_state(control.module, control.state),
                    action_name(command),
                );
                if let Some(command) = command {
                    if let Err(e) = self.ports.input.press(command).await {
                        tracing::warn!("carlife.input_send_failed err={e}");
                    }
                }
            }
            HU_ERROR_CODE => {
                self.status
                    .with(|s| s.carlife.error_bytes = Some(message.body.len()));
                tracing::warn!(
                    "carlife.msg.recv service_type={} bytes={}",
                    names::ServiceType(HU_ERROR_CODE),
                    message.body.len()
                );
            }
            other => self.unknown(&chunk, Some(other), "unhandled"),
        }
        Ok(())
    }

    /// One fix, handed to the phone's half of the bridge.
    ///
    /// What the phone does with the sentences is its own business — it asks for
    /// the ones it wants, and LIVI writes out only those. A car that reports no
    /// fix has nothing to hand over and is told apart from one whose clock is
    /// unset: the first is a position the phone may already hold and has to give
    /// up, the second leaves the phone to its own position rather than to a
    /// made-up one, and there is nothing to say.
    fn hand_to_phone(&mut self, fix: &proto::CarGps) {
        if fix.antenna_state != 1 {
            self.take_back_from_phone();
            return;
        }
        let Some(block) = gps::sentences(fix, self.gcj02) else {
            return;
        };
        self.push_location(&block);
        self.handed = Some(*fix);
        if !self.delivered {
            self.delivered = true;
            tracing::info!("carlife.car_gps_handed sentences={}", block.lines().count());
        }
    }

    /// The car's fix, gone: the phone is told so, once.
    ///
    /// Only ever said after a fix went out — a phone given nothing has nothing
    /// to give up. Where the car has gone altogether, the caller is the end of
    /// the session, and the phone outlives it: CarPlay here is wireless, and
    /// what it keeps of a car that has driven off is the last place it was told.
    fn take_back_from_phone(&mut self) {
        let Some(at) = self.handed.take() else {
            return;
        };
        // What went out had a clock, so the sentences that take it back have one.
        if let Some(block) = gps::no_fix(&at) {
            self.push_location(&block);
            tracing::info!("carlife.car_gps_withdrawn");
        }
    }

    /// The one way to the phone: the block of sentences, as it stands.
    fn push_location(&self, block: &str) {
        self.location.fix(block);
    }

    /// The car's authentication challenge, answered with the phone's key.
    ///
    /// A challenge that cannot be answered is not answered at all: the app sends
    /// nothing when it cannot put one through its key, and a car given an answer
    /// it cannot check is no better off than one given none — except that it was
    /// lied to. The car does not get to hear about the failure either way; it
    /// works it out for itself, and says so with `HU_AUTHEN_RESULT`.
    ///
    /// A session handed no key skips the exchange altogether and carries on. The
    /// head unit asks again every half minute and is skipped again, so the line
    /// is `debug`: the operator was told once, where the key was read.
    async fn answer(&mut self, challenge: &str) -> Result<()> {
        // Reported before it is attempted, so that a challenge nothing can
        // answer shows up as asked-and-unanswered rather than as never asked.
        self.status.with(|s| {
            s.carlife.challenge = Some(challenge.to_string());
            s.carlife.challenge_answered = Some(false);
        });
        let Some(key) = self.auth.as_ref() else {
            tracing::debug!(
                "carlife.msg.recv service_type={} randomValue={challenge:?} action=none \
                 reason=no_key",
                names::ServiceType(HU_AUTHEN_REQUEST)
            );
            return Ok(());
        };
        let Some(value) = key.answer(challenge) else {
            return Ok(());
        };
        tracing::info!(
            "carlife.msg.recv service_type={} randomValue={challenge:?} action=answered \
             encryptValue_chars={}",
            names::ServiceType(HU_AUTHEN_REQUEST),
            value.len()
        );
        self.status
            .with(|s| s.carlife.challenge_answered = Some(true));
        let body = proto::authen_response(&value);
        self.send(MD_AUTHEN_RESPONSE, &body).await
    }

    /// The car's channel number, judged, and the car told what a phone makes of
    /// it. See `auth::channel_is_legal` for what the judgement is.
    ///
    /// Called from `HU_INFO`, where the car learns who is answering and the
    /// verdict follows `MD_INFO`; a car that introduced itself before it named a
    /// channel has its number judged as soon as it arrives instead. A car that
    /// named no number at all is not judged: there is nothing to have an opinion
    /// about, and a verdict sent anyway would be an opinion about nothing.
    ///
    /// The verdict itself is sent whether the number is accepted or refused. A
    /// phone that does not accept a car is expected to disconnect from it, and
    /// this device does not: the car is the only way the phone's screen reaches a
    /// panel, and a channel number that is not one the app serves is a reason to
    /// say so rather than to take the picture away. The car is free to act on the
    /// verdict, which is the same thing a real phone would be telling it.
    async fn judge(&mut self) -> Result<()> {
        let Some(channel) = self.car_channel.clone() else {
            // Nothing to have an opinion about, so nothing is sent either.
            tracing::warn!("carlife.channel_check result=skipped reason=no_statistics");
            return Ok(());
        };
        let legal = auth::channel_is_legal(&channel);
        self.status.with(|s| s.carlife.channel_legal = Some(legal));
        if legal {
            tracing::info!(
                "carlife.msg.send service_type={} channel={channel:?} authenResult=true",
                names::ServiceType(MD_AUTHEN_RESULT)
            );
        } else {
            tracing::warn!(
                "carlife.msg.send service_type={} channel={channel:?} authenResult=false",
                names::ServiceType(MD_AUTHEN_RESULT)
            );
        }
        let body = proto::authen_result(legal);
        self.send(MD_AUTHEN_RESULT, &body).await
    }

    /// A chunk on any channel but the command channel.
    ///
    /// Two of the other five carry anything: the car's input, and its
    /// microphone — the only audio that travels in this direction, on the one
    /// channel that carries speech both ways. The microphone is handed on as it
    /// arrived; what to do with it is the program's, and it is the program that
    /// knows what coding the phone asked for.
    async fn other_channel(&mut self, chunk: frame::Chunk) {
        if chunk.channel == frame::VR {
            self.car_microphone(chunk).await;
            return;
        }
        if chunk.channel != frame::TOUCH {
            self.unknown(&chunk, None, "channel_unread");
            return;
        }
        let Some(message) = frame::decode(frame::TOUCH, &chunk.body) else {
            tracing::warn!(
                "carlife.command_dropped channel=touch reason=decode_failed bytes={} body={}",
                chunk.body.len(),
                hex(&chunk.body)
            );
            return;
        };
        let command = match message.service_type {
            TOUCH_ACTION => match proto::decode_touch_action(&message.body) {
                Some(touch) => Some(self.touch(touch)),
                None => {
                    tracing::warn!(
                        "carlife.msg.recv service_type={} action=none reason=missing_fields",
                        names::ServiceType(TOUCH_ACTION)
                    );
                    None
                }
            },
            TOUCH_HARD_KEY => match proto::decode_hard_key(&message.body) {
                Some(key) => {
                    let command = command_for(key);
                    // Every press is a line, mapped or not: a panel key is the
                    // one thing on the car's side this program decides what to
                    // do with, and nothing else records that it was pressed.
                    tracing::info!(
                        "carlife.msg.recv service_type={} keycode={:#04x}({}) action={}",
                        names::ServiceType(TOUCH_HARD_KEY),
                        key,
                        names::keycode(key),
                        action_name(command)
                    );
                    command
                }
                None => {
                    tracing::warn!(
                        "carlife.msg.recv service_type={} action=none reason=missing_field",
                        names::ServiceType(TOUCH_HARD_KEY)
                    );
                    None
                }
            },
            other => {
                self.unknown(&chunk, Some(other), "unhandled");
                None
            }
        };
        let Some(command) = command else {
            return;
        };
        // Failures are the phone's to have: a press that arrives before the event
        // channel is up is dropped by the sink with a line of its own.
        if let Err(e) = self.ports.input.press(command).await {
            tracing::warn!("carlife.input_send_failed err={e}");
        }
    }

    /// One block of the car's microphone, from the channel speech also comes
    /// down.
    ///
    /// Raw 16 kHz mono PCM with no protobuf around it — the guide is explicit
    /// that the voice channel takes its data unframed, and the car's library
    /// writes a header and then the samples — so there is nothing to parse and
    /// nothing to interpret here.
    async fn car_microphone(&mut self, chunk: frame::Chunk) {
        let Some(message) = frame::decode(frame::VR, &chunk.body) else {
            tracing::warn!(
                "carlife.voice_dropped channel=vr reason=decode_failed bytes={} body={}",
                chunk.body.len(),
                hex(&chunk.body)
            );
            return;
        };
        if message.service_type != VR_MIC_DATA {
            self.unknown(&chunk, Some(message.service_type), "unhandled");
            return;
        }
        if !self.mic_recording {
            // The car keeps sending for a moment after it is told to stop. Two
            // blocks at most, and nothing to say about them.
            tracing::trace!("carlife.mic_dropped reason=not_recording");
            return;
        }
        self.ports.voice.mic(&message.body);
    }

    /// One touch action, as the report the phone wants: one six-byte slot per
    /// finger the descriptor declares, and the car sends one finger, so the
    /// second slot is always empty.
    ///
    /// The release names where the finger was. The car repeats the last position
    /// for it, and that is what the phone needs: it completes a tap only when the
    /// finger lifts inside the control it went down on, so a release at the
    /// origin reads as the finger jumping to the top left corner and the tap is
    /// cancelled instead — a button that animates and does nothing.
    fn touch(&mut self, touch: proto::TouchAction) -> Command {
        if touch.action == TOUCH_UP {
            let (x, y) = self.last_touch.unwrap_or((0, 0));
            return Command::Touch([TouchContact { down: false, x, y }, TouchContact::default()]);
        }
        let (x, y) = self.on_canvas(touch.x, touch.y);
        self.last_touch = Some((x, y));
        Command::Touch([TouchContact { down: true, x, y }, TouchContact::default()])
    }

    /// What the video channel carries, and where each number came from: the
    /// settings file first, then the channel table, then the car. The two are
    /// taken one at a time, because the file may name one and not the other.
    fn screen_in_place_of(
        &self,
        named: proto::VideoEncoderInfo,
    ) -> (proto::VideoEncoderInfo, &'static str, &'static str) {
        let table = self.channel_entry.preset;
        let resolution = self
            .settings
            .screen
            .size
            .map(|r| (r.width as i32, r.height as i32, "config"))
            .or_else(|| table.map(|p| (p.width as i32, p.height as i32, "channel_map")))
            .unwrap_or((named.width, named.height, "car"));
        let fps = self
            .settings
            .screen
            .fps
            .map(|fps| (fps as i32, "config"))
            .or_else(|| table.map(|p| (p.fps as i32, "channel_map")))
            .unwrap_or((named.frame_rate, "car"));
        (
            proto::VideoEncoderInfo {
                width: resolution.0,
                height: resolution.1,
                frame_rate: fps.0,
            },
            resolution.2,
            fps.1,
        )
    }

    /// The size the picture is drawn at, which is the size the car was answered
    /// with: one field, with nothing left to choose between.
    fn canvas(&self) -> (u32, u32) {
        self.screen_in_force
            .map_or((u32::from(u16::MAX), u32::from(u16::MAX)), |screen| {
                (screen.width.max(1) as u32, screen.height.max(1) as u32)
            })
    }

    /// The car's own pixels are the phone's: `INIT_DONE` told it which picture to
    /// measure its touches in, so a touch arrives in those numbers already and is
    /// only clamped.
    fn on_canvas(&self, x: i32, y: i32) -> (u16, u16) {
        clamped(x, y, self.canvas())
    }

    /// Sends the video heartbeat, if the channel has been quiet long enough to
    /// owe one.
    ///
    /// Pictures arrive on the video queue and are written as they come, so there
    /// is nothing here to send while they do. A heartbeat goes out once they
    /// stop, which is what tells the car the channel is still ours.
    async fn tick(&mut self) -> Result<()> {
        if self.started_at.is_none() {
            // Nothing has asked for a picture, so nothing is sent. The tick is
            // still alive, because it is what notices when that changes.
            return Ok(());
        }
        let idle = self
            .channel_touched
            .map_or(true, |touched| touched.elapsed() >= HEARTBEAT);
        if idle {
            self.channel_touched = Some(Instant::now());
            self.send(VIDEO_HEARTBEAT, &[]).await
        } else {
            Ok(())
        }
    }

    /// Writes one frame into a pipe the car has not used, and says what became
    /// of it.
    ///
    /// What a write costs is the only thing this side can learn about the other:
    /// it completes once the host has read the endpoint, and it does not while
    /// nobody is reading. So a car that configured the device and then went
    /// quiet is told apart by one frame — a host that takes it is a host that is
    /// listening and waiting to be spoken to, and one that leaves it queued
    /// never opened the pipe at all. The frame is a video heartbeat: the
    /// emptiest message the protocol has, and one a head unit that has not
    /// started the encoder drops.
    ///
    /// A timeout can leave a partial outer frame on the wire. Retire the
    /// connection instead of appending a new header to that partial body.
    async fn probe(&mut self) -> Result<()> {
        tokio::time::timeout(PROBE_WAIT, self.send(VIDEO_HEARTBEAT, &[]))
            .await
            .context("CarLife idle probe timed out")??;
        tracing::info!("carlife.probe result=sent");
        Ok(())
    }

    /// One picture from the CarPlay side, on the video channel.
    ///
    /// A frame that arrives before the car has started the encoder, or while it
    /// has it paused, is dropped rather than queued: the car is not expecting
    /// pictures then, and one held back would arrive attached to a timestamp
    /// measured from a start that has since been reset.
    async fn send_video(&mut self, frame: Frame) -> Result<()> {
        let Some(started_at) = self.started_at else {
            return Ok(());
        };
        let timestamp_ms = started_at.elapsed().as_millis() as u32;
        self.channel_touched = Some(Instant::now());
        self.send_frame(VIDEO_DATA, timestamp_ms, &frame.data).await
    }

    /// Asks the phone to encode a keyframe now.
    ///
    /// Nothing is asked while the phone has no screen stream open: a session's
    /// first start is the car asking before CarPlay has connected, and there is
    /// no encoder behind that request. A stream that opens afterwards begins
    /// with a keyframe of its own, so the request is not owed then either.
    ///
    /// The CarLife protocol has no message that means this, so it goes out on
    /// the CarPlay side's event channel, where a CarPlay session's own commands
    /// travel. Two calls inside `KEYFRAME_INTERVAL` are one request: a car that
    /// restarts the encoder twice asks twice otherwise, and the second answer is
    /// another picture nobody needs.
    async fn request_keyframe(&mut self) {
        let open = self
            .phone_screen
            .as_ref()
            .is_some_and(|screen| *screen.borrow());
        if !open {
            tracing::debug!("carlife.video.keyframe_request_skipped reason=no_stream");
            return;
        }
        let now = Instant::now();
        if self
            .keyframe_asked
            .is_some_and(|asked| now.duration_since(asked) < KEYFRAME_INTERVAL)
        {
            return;
        }
        self.keyframe_asked = Some(now);
        if let Err(e) = self.ports.input.press(Command::KeyFrame).await {
            tracing::warn!("carlife.video.keyframe_request_failed err={e}");
        }
    }

    /// What a phone sends as a song starts, in the order it reaches the car.
    ///
    /// The player first — the format, a stop, and the same format again, the
    /// stop being what puts down a player the car may still be holding from the
    /// song before — and then the module that plays it, idle and then running.
    /// The module statuses come last because that is where they land when a
    /// phone sends them: they go through the command channel's queue while the
    /// media messages are written to their socket directly, so a start that
    /// names the module first arrives with it last.
    async fn start_song(&mut self, (rate, channels): (u32, u16)) -> Result<()> {
        let body = proto::media_init(rate, channels);
        self.send(MEDIA_INIT, &body).await?;
        self.send(MEDIA_STOP, &[]).await?;
        self.send(MEDIA_INIT, &body).await?;
        self.report_music(proto::MUSIC_IDLE).await?;
        self.report_music(proto::MUSIC_RUNNING).await
    }

    /// One thing the phone's audio produced, on the media channel.
    ///
    /// A stream that opens is a song starting, and gets what a start gets. The
    /// second message for a stream already open in the format it names is the
    /// same player announced twice, and says nothing: a stream that opens after
    /// a silence — which is every start, since the silence put the format down —
    /// is the case this is here for.
    async fn send_media(&mut self, item: Media) -> Result<()> {
        match item {
            Media::Format { rate, channels } => {
                if self.media_format == Some((rate, channels)) {
                    return Ok(());
                }
                tracing::info!(
                    "carlife.msg.send service_type={} sampleRate={rate} channelConfig={channels} \
                     sampleFormat=16",
                    names::ServiceType(MEDIA_INIT)
                );
                self.media_format = Some((rate, channels));
                self.status
                    .with(|s| s.carlife.media = Some((rate, channels)));
                self.start_song((rate, channels)).await
            }
            Media::Pcm { timestamp_ms, data } => {
                // The media channel takes no reply, so this is the one place
                // this side can say the phone's sound reached the wire — with
                // the timestamp it went out on, which is the field a car that
                // plays none of it may be reading as something else.
                if !self.media_streaming {
                    self.media_streaming = true;
                    tracing::info!(
                        "carlife.media_streaming timeStamp={timestamp_ms} bytes={}",
                        data.len()
                    );
                }
                self.send_frame(MEDIA_DATA, timestamp_ms, &data).await
            }
            // The phone stopped playing. Saying so is what lets the car put down
            // what it took up for the stream rather than hold it over silence.
            Media::Ended => {
                self.media_format = None;
                self.media_streaming = false;
                self.send(MEDIA_STOP, &[]).await
            }
        }
    }

    /// One thing the phone's navigation prompt produced, on the TTS channel.
    ///
    /// The car is told the format with the first frame and not before: the INIT
    /// is what sets a player up, and a player set up over silence is one the car
    /// has an open channel for and nothing to put in. The frames themselves are
    /// 20 ms of 16 kHz mono, one message each — the channel's body cap is 50 KB
    /// and a frame is 640 bytes, so nothing here needs splitting.
    async fn send_navi(&mut self, item: Navi) -> Result<()> {
        match item {
            Navi::Format { rate, channels } => {
                // The same format as the last one is not a new player, and
                // restarting it mid-sentence would be heard as one.
                if self.navi_format == Some((rate, channels)) {
                    return Ok(());
                }
                // A player already open at another format is put down first: the
                // car builds one from the INIT it is sent, and two of them for
                // one voice is the kind of thing that is only heard, not seen.
                self.close_navi().await?;
                self.navi_format = Some((rate, channels));
                Ok(())
            }
            Navi::Pcm { timestamp_ms, data } => {
                // Every frame is the prompt still going on, so every frame puts
                // the end of it further away.
                self.nav_deadline = Some(Instant::now() + TTS_IDLE);
                if !self.navi_open {
                    let (rate, channels) = self.navi_format.unwrap_or((16_000, 1));
                    self.navi_open = true;
                    tracing::info!(
                        "carlife.msg.send service_type={} sampleRate={rate} \
                         channelConfig={channels} sampleFormat=16",
                        names::ServiceType(NAVI_TTS_INIT)
                    );
                    self.send(NAVI_TTS_INIT, &proto::media_init(rate, channels))
                        .await?;
                }
                self.send_frame(NAVI_TTS_DATA, timestamp_ms, &data).await
            }
            Navi::Ended => self.close_navi().await,
        }
    }

    /// Tells the car the prompt is over, once.
    ///
    /// Called both when the phone says so and when it has gone quiet for longer
    /// than `TTS_IDLE`, which is why it has to be safe to call twice: the phone
    /// often leaves the stream open after the last word, and the second END
    /// would be closing a player that is not there.
    async fn close_navi(&mut self) -> Result<()> {
        self.nav_deadline = None;
        if !self.navi_open {
            return Ok(());
        }
        self.navi_open = false;
        tracing::debug!(
            "carlife.msg.send service_type={}",
            names::ServiceType(NAVI_TTS_END)
        );
        self.send(NAVI_TTS_END, &[]).await
    }

    /// One thing the phone's speech produced, on the voice channel.
    ///
    /// The same three messages as the navigation channel and in the same order,
    /// with two differences: the body is what the phone's speech stream produced
    /// — a call or the assistant, which the car plays on the one channel it
    /// keeps for speech that runs both ways — and there is no idle timeout. A
    /// prompt that stops talking has ended; a call that stops talking has not.
    async fn send_voice(&mut self, item: Voice) -> Result<()> {
        match item {
            Voice::Format { rate, channels } => {
                // The same format for a player that is already open in it is one
                // announced twice. A player that was closed is not that: the
                // recording ends with it, so the next request has to ask for it
                // again — the phone's own app announces every one of them.
                if self.voice_open && self.voice_format == Some((rate, channels)) {
                    return Ok(());
                }
                // A player open at another format is put down first, for the
                // reason the prompt channel does the same — and putting it down
                // stops the recording, so the new one starts it again below.
                if self.voice_open {
                    self.close_voice().await?;
                }
                self.voice_format = Some((rate, channels));
                self.open_voice().await
            }
            Voice::Pcm { timestamp_ms, data } => {
                if !self.voice_open {
                    self.open_voice().await?;
                }
                self.send_frame(VR_DATA, timestamp_ms, &data).await
            }
            Voice::Ended => self.close_voice().await,
        }
    }

    /// Opens the voice player, and the car's microphone with it.
    ///
    /// The phone asks for the two together: a stream that runs both ways is one
    /// it is listening on, and the first thing it sends about it is the command
    /// that opens the microphone. So the car is told to record before it is told
    /// the format — the order the phone's own messages arrive in.
    async fn open_voice(&mut self) -> Result<()> {
        self.voice_open = true;
        self.report_recording(true).await?;
        let (rate, channels) = self.voice_format.unwrap_or((16_000, 1));
        tracing::info!(
            "carlife.msg.send service_type={} sampleRate={rate} \
             channelConfig={channels} sampleFormat=16",
            names::ServiceType(VR_INIT)
        );
        self.send(VR_INIT, &proto::media_init(rate, channels)).await
    }

    /// Closes the voice player, and the recording with it.
    async fn close_voice(&mut self) -> Result<()> {
        if !self.voice_open {
            return Ok(());
        }
        self.voice_open = false;
        tracing::debug!(
            "carlife.msg.send service_type={}",
            names::ServiceType(VR_STOP)
        );
        self.send(VR_STOP, &[]).await?;
        self.report_recording(false).await
    }

    /// Starts or stops the car's recording, and says whether the voice channel
    /// is live.
    ///
    /// Two messages, both sent once per change rather than once per block: the
    /// command that opens and closes the microphone, and the module state the
    /// car reads to decide what to do with the music underneath. They go
    /// together because they have one cause — the voice channel is, or is no
    /// longer, open.
    async fn report_recording(&mut self, on: bool) -> Result<()> {
        if self.mic_recording == on {
            return Ok(());
        }
        self.mic_recording = on;
        let (command, state) = if on {
            tracing::info!(
                "carlife.msg.send service_type={} action=record_start",
                names::ServiceType(MIC_RECOG_START)
            );
            (MIC_RECOG_START, proto::VR_RUNNING)
        } else {
            tracing::info!(
                "carlife.msg.send service_type={} action=record_end",
                names::ServiceType(MIC_RECORD_END)
            );
            (MIC_RECORD_END, proto::MODULE_IDLE)
        };
        self.send(command, &[]).await?;
        let body = proto::module_status(proto::VR_MODULE, state);
        // The car is told on the voice channel as well, and first: the two are
        // written from different threads on the phone, and on the wire this one
        // leads.
        tracing::debug!(
            "carlife.msg.send service_type={}",
            names::ServiceType(VR_MODULE_STATUS)
        );
        self.send_frame(VR_MODULE_STATUS, 0, &body).await?;
        self.send(MODULE_STATUS, &body).await
    }

    /// One thing the phone said it is playing, folded into what is known and
    /// then written out.
    ///
    /// The phone describes one attribute at a time and the car's message is the
    /// whole song, so every update sends the song as it now stands: the panel
    /// redraws once per attribute, which is what the phone's own panel does
    /// with the same messages. An update that says nothing new is not worth a
    /// message.
    ///
    /// The cover art is the one thing that is not a field of that message's
    /// subject: it is a file, it arrives after the song it belongs to, and a
    /// song the panel has not been told about is not one to attach it to yet.
    ///
    /// It is held until the phone sends another, or until a song that carries a
    /// length says a new one has started — see the arm below for why that is
    /// the only moment at which a stale cover can be told from an early one.
    async fn send_playing(&mut self, item: NowPlaying) -> Result<()> {
        match item {
            NowPlaying::Track(update) => {
                // A length is sent for a song and never for a change of play
                // state, and it arrives with the rest of the new song rather
                // than after it — so it is what says here that a song has
                // started. The cover that is held belongs to the one before
                // it: a file transfer names no song, so there is no later
                // moment at which the two could be told apart, and a new song
                // that arrives without a picture would otherwise wear the last
                // one's. It goes down here, and the song goes out without a
                // cover until its own arrives.
                let started = update.duration_s.is_some();
                let before = self.track.clone();
                self.track.merge(update);
                if self.track == before && !started {
                    return Ok(());
                }
                if started {
                    self.art = None;
                    self.publish_cover();
                }
            }
            // Where the song is, which is a message of its own rather than part
            // of the song's. It is kept rather than sent: the phone reports it
            // when it changes and not on a clock, and `send_progress` is what
            // turns a reading into the position the car draws right now.
            NowPlaying::Position(position) => {
                let had_reading = self.playhead.is_some();
                let was_moving = self.playhead.is_some_and(|playhead| playhead.moving);
                // A reading with no play state is about the position alone:
                // the song is doing what the last message said it was, and
                // taking it for paused here would stop the bar until the phone
                // said otherwise.
                let moving = position.playing.unwrap_or(was_moving);
                self.playhead = Some(Playhead {
                    elapsed: Duration::from_millis(u64::from(position.elapsed_ms)),
                    at: Instant::now(),
                    moving,
                });
                // The phone decides when to send these, so how often it does —
                // and what one costs across a pause or a drag — is not
                // something this side can know any other way. Off for now: it
                // arrives once a second for the length of a song.
                // tracing::debug!(
                //     "carlife.media_position elapsed={} playing={moving} stated={}",
                //     position.elapsed_ms,
                //     position.playing.is_some()
                // );
                // A change of play state is the media channel's news: the car's
                // own pause, and a resume only after a pause — a song that
                // started with the channel is not one being resumed, and was
                // told as the stream opened. The phone repeats the state with
                // every reading, so only a change of it is worth a message.
                if let Some(playing) = position.playing {
                    if playing == was_moving {
                        return Ok(());
                    }
                    if playing && had_reading {
                        self.send(MEDIA_RESUME_PLAY, &[]).await?;
                        // And then a start again, everything a start gets: a
                        // player the car put down for the pause is one it is
                        // given back the way it was given it. A resume with no
                        // stream open has no format to announce, and is the
                        // message on its own.
                        if let Some(format) = self.media_format {
                            self.start_song(format).await?;
                        }
                    } else if !playing {
                        self.send(MEDIA_PAUSE, &[]).await?;
                    }
                    self.status.with(|s| s.now_playing.playing = Some(playing));
                }
                return Ok(());
            }
            NowPlaying::Artwork(image) => {
                // The car reads the song and its cover from one command-channel
                // message, and the reference keeps a cover under 30 KB for it.
                // A cover too large for that has already been re-encoded by the
                // program, so what arrives here is either small enough or not
                // going to be. This is the backstop: the song still goes, the
                // cover does not, and the message stays one the car can take.
                if image.len() > proto::MAX_ARTWORK {
                    tracing::warn!(
                        "carlife.media_cover_dropped bytes={} cap_bytes={}",
                        image.len(),
                        proto::MAX_ARTWORK
                    );
                    return Ok(());
                }
                // A file transfer that carried nothing is the phone saying this
                // song has no picture. It is not ignored: it takes the place of
                // the cover that is held — which is what puts the last song's
                // down — and the message that follows carries the field empty,
                // which is what the phone sends for a song it has no picture
                // for.
                if self.art.as_deref() == Some(image.as_slice()) {
                    return Ok(());
                }
                if image.is_empty() {
                    tracing::debug!("carlife.media_cover_empty action=send_empty");
                }
                self.art = Some(image);
                // The page draws it as soon as it is here rather than when the
                // song it belongs to goes out: it is the same picture the car
                // will be given, and a cover often arrives after the title.
                self.publish_cover();
            }
        }

        // An app name on its own is not a song, and the panel is better left
        // with the last song it was told than emptied by the play state.
        if self.track.is_silent() {
            return Ok(());
        }
        self.publish_song();
        self.write_media().await
    }

    /// Tells the car what the module playing the song is doing.
    ///
    /// One message per state, on the command channel, and the line the log
    /// carries for it — in the car's own field names, so the two can be read
    /// side by side. Both states of a start go out this way, one after the
    /// other, before the media channel is told anything.
    async fn report_music(&mut self, state: i32) -> Result<()> {
        tracing::info!(
            "carlife.msg.send service_type={} cnt=1 moduleID_0={}({}) statusID_0={state}({})",
            names::ServiceType(MODULE_STATUS),
            proto::MUSIC_MODULE,
            names::module(proto::MUSIC_MODULE),
            names::module_state(proto::MUSIC_MODULE, state)
        );
        let body = proto::module_status(proto::MUSIC_MODULE, state);
        self.send(MODULE_STATUS, &body).await
    }

    /// Puts the song on the status page, which is the one place anyone but the
    /// car can see it.
    ///
    /// Reported before the message is written rather than after: the page is a
    /// report of what is playing, not of what has been written to the socket.
    fn publish_song(&self) {
        let track = &self.track;
        self.status.with(|s| {
            s.now_playing.source = track.source.clone();
            s.now_playing.song = track.song.clone();
            s.now_playing.artist = track.artist.clone();
            s.now_playing.album = track.album.clone();
            s.now_playing.duration_s = track.duration_s;
        });
    }

    /// And the cover, which the page draws from a path of its own.
    ///
    /// The same picture the car is given, `cover()` and all: the page and the
    /// panel are meant to show one thing, and a cover that differs between them
    /// would be a difference with nothing behind it.
    fn publish_cover(&self) {
        self.status.artwork_changed(self.cover().to_vec());
    }

    /// The cover for the song: what the phone sent, and nothing when it sent
    /// none.
    ///
    /// A song whose app has no cover goes out with the field present and empty,
    /// which is what the phone itself sends in that case. A cover the phone sent
    /// has already been made to fit by the program.
    fn cover(&self) -> &[u8] {
        self.art.as_deref().unwrap_or_default()
    }

    /// The whole of what is known about the song, as the car's one message.
    ///
    /// What `send_playing` calls once the phone's word is folded in.
    async fn write_media(&mut self) -> Result<()> {
        // A song that has been emptied since is not one to tell the panel
        // about: the last one it was told is better than a blank.
        if self.track.is_silent() {
            return Ok(());
        }
        let song = self.track.song.as_deref().unwrap_or_default();
        let artist = self.track.artist.as_deref().unwrap_or_default();
        let album = self.track.album.as_deref().unwrap_or_default();
        // The source the car is given is a stamp, not the app: see
        // `proto::media_info`. The size rather than a flag, so this line and the
        // car's own can be put side by side: the panel takes the picture from
        // this message and nothing else, so a size that does not match is the
        // whole difference.
        //
        // `debug` rather than `info`: an app that puts its lyrics in the title
        // has the phone sending a new one per line, so this is per-event detail
        // however much it looks like one line per song.
        let cover = self.cover();
        let source = proto::source_stamp();
        tracing::debug!(
            "carlife.msg.send service_type={} source={source} song={song:?} artist={artist:?} \
             album={album:?} albumArt_kb={:.1} duration={}",
            names::ServiceType(MEDIA_INFO),
            cover.len() as f64 / 1024.0,
            self.track.duration_s.unwrap_or(0)
        );
        let body = proto::media_info(&self.track, cover, &source);
        self.send(MEDIA_INFO, &body).await
    }

    /// Tells the car where the song is.
    ///
    /// What the car draws its bar from is a position, so what it is given is the
    /// one the phone reported plus the time since: between two reports the song
    /// keeps playing, and a bar redrawn from the last reading alone would stand
    /// still until the next. A paused song is told where it stopped, which is
    /// the reading alone, and told it once — the number does not move, and the
    /// car is not given the same position twice.
    async fn send_progress(&mut self) -> Result<()> {
        let Some(playhead) = self.playhead else {
            return Ok(());
        };
        if self.track.is_silent() {
            return Ok(());
        }
        let ms = position_at(playhead, Instant::now(), self.track.duration_s);
        if self.progress_sent == Some(ms) {
            return Ok(());
        }
        // The first one is a line: the media channel takes no reply, so a
        // position written is the only evidence this side has that the song
        // reached the panel's bar at all.
        if self.progress_sent.is_none() {
            tracing::info!(
                "carlife.msg.send service_type={} progressBar={ms} duration={}",
                names::ServiceType(MEDIA_PROGRESS_BAR),
                self.track.duration_s.unwrap_or(0)
            );
        }
        self.progress_sent = Some(ms);
        let body = proto::media_progress_bar(ms as i32);
        self.send(MEDIA_PROGRESS_BAR, &body).await?;
        // The page draws the bar the car was given, so what it is handed is the
        // number that went out rather than one computed again for it.
        self.status.with(|s| s.now_playing.progress_ms = Some(ms));
        Ok(())
    }

    /// One message out on the command channel.
    async fn send(&mut self, service_type: u32, body: &[u8]) -> Result<()> {
        self.send_frame(service_type, 0, body).await
    }

    /// One message out, on the channel its number names.
    ///
    /// The channel is the number's top half-word and is written from it rather
    /// than passed separately, so the two cannot disagree.
    ///
    /// A body larger than the channel allows is dropped here rather than
    /// written. The car's own reader refuses such a message, and refusing it
    /// means the length no longer matches what is on the wire: the whole channel
    /// goes with it. Dropping it costs one message; writing it costs the
    /// session.
    async fn send_frame(
        &mut self,
        service_type: u32,
        timestamp_ms: u32,
        body: &[u8],
    ) -> Result<()> {
        let channel = service_type >> 16;
        let cap = frame::max_body(channel);
        if body.len() > cap as usize {
            tracing::warn!(
                "carlife.msg.send service_type={} action=dropped bytes={} cap_bytes={cap}",
                names::ServiceType(service_type),
                body.len()
            );
            return Ok(());
        }
        let message = frame::encode(channel, service_type, timestamp_ms, body);
        match self
            .writer
            .send(frame::Chunk {
                channel,
                body: message,
            })
            .await
        {
            Err(e) if channel == frame::VIDEO && e.kind() == std::io::ErrorKind::WouldBlock => {
                tracing::warn!("carlife.video.queue_full service={service_type:#010x} err={e}");
                if service_type == VIDEO_DATA {
                    self.request_keyframe().await;
                }
                Ok(())
            }
            result => result.with_context(|| format!("write {service_type:#010x}")),
        }
    }
}

/// Where the panel's bar belongs at `now`, from what the phone last said.
///
/// The phone's reading is where the song was when it said so, so what is told is
/// that reading plus the time since while the song is moving, and the reading
/// alone while it is not: a paused bar stays where it was put. A position past
/// the length is a song that has finished rather than one gone on, so it is held
/// there — the length being known only when the phone has said it.
fn position_at(playhead: Playhead, now: Instant, length_s: Option<i32>) -> u32 {
    let elapsed = if playhead.moving {
        playhead.elapsed + now.saturating_duration_since(playhead.at)
    } else {
        playhead.elapsed
    };
    let ms = elapsed.as_millis().min(u128::from(u32::MAX)) as u32;
    match length_s.filter(|seconds| *seconds > 0) {
        Some(seconds) => ms.min((seconds as u32).saturating_mul(1_000)),
        None => ms,
    }
}

/// The fix as it is compared between reports: the clock fields cleared, because
/// a car that has not moved reports the same position with a later timestamp,
/// and only a change in what it says about the position is worth a line.
fn untimed(fix: proto::CarGps) -> proto::CarGps {
    proto::CarGps {
        year: 0,
        month: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        timestamp_ms: 0,
        ..fix
    }
}

/// The clock both of the car's stamped messages are read at.
const UTC_PLUS_EIGHT: FixedOffset = match FixedOffset::east_opt(8 * 3600) {
    Some(offset) => offset,
    None => panic!("eight hours east of UTC is a valid offset"),
};

/// The moment the car stamped its report with, as the clock that reads it.
///
/// Both the position and the speed carry milliseconds since the epoch, and the
/// board's own clock is not the car's — a car whose reports are being read here
/// is a car this machine is in, so what the message says is the only time the
/// report is true at. The wall clock it is written in is UTC+8, to the second,
/// with the offset spelled out: nothing in the protocol names a zone.
///
/// A stamp of 0 is a car that left the optional field out, and that reads as
/// `none` rather than as 1970.
pub(crate) fn clock(epoch_ms: u64) -> String {
    if epoch_ms == 0 {
        return "none".to_string();
    }
    match DateTime::from_timestamp_millis(epoch_ms as i64) {
        Some(at) => at
            .with_timezone(&UTC_PLUS_EIGHT)
            .to_rfc3339_opts(SecondsFormat::Secs, false),
        // A stamp outside the calendar's range is a field that is not a
        // timestamp at all; what the car did send is more use than a date made
        // up here to stand in for it.
        None => format!("{epoch_ms}ms"),
    }
}

#[cfg(test)]
#[path = "../tests/session/mod.rs"]
mod tests;

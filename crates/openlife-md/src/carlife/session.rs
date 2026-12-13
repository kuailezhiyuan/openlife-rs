//! One CarLife session: the conversation the car starts, over whichever pipe the
//! USB side handed us.
//!
//! The car speaks first and every step is its idea, so this is a state machine
//! that reacts rather than one that drives. It is written against
//! `AsyncRead + AsyncWrite` rather than against the gadget so it can be run —
//! and tested — over an ordinary in-memory pipe; `gadget` supplies the other
//! end of that pipe on the board.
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

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use openlife_proto::auth;
use crate::channels::ChannelEntry;
use crate::link::Location;
use crate::machine::Machine;
use openlife_proto::media::{Media, Navi, Voice};
use openlife_proto::now_playing::{NowPlaying, Track};
use crate::outlet::{Frame, Video};
use crate::ports::Ports;
use openlife_proto::press::{Command, TouchContact, PHONE_DROP, PHONE_HOOK_SWITCH, PHONE_MUTE};
use crate::report::{Geometry, Physical, Report, Statistic};
use crate::gps;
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

/// Runs one session until the car goes away.
///
/// `carplay` is told `true` the first time the car has been given our device
/// information — from that point the session is up and the CarPlay side has
/// somewhere to hand its streams — and `false` once, when the session ends for
/// any reason. On the board that switch is what starts and stops the whole
/// CarPlay half; see `main`.
///
/// `auth` is the key the car's challenge is answered with. It comes from the
/// caller rather than from a file: the key is built into the binary, and a
/// session handed `None` skips the challenge and runs on rather than failing.
///
/// `ports` is everything else the session needs from the program: where a key
/// goes, what the host is told, the pictures it carries, and where it reports.
pub async fn run<S>(
    stream: S,
    settings: &Machine,
    auth: Option<auth::Signer>,
    ports: &Ports<'_>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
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
    let (mut video, mut media, mut navi, mut voice, mut playing, phone_screen, mut keyframes) =
        match ports.outlet.take_video() {
            Some(rx) => (
                Some(rx),
                ports.outlet.take_media(),
                ports.outlet.take_navi(),
                ports.outlet.take_voice(),
                ports.outlet.take_playing(),
                Some(ports.outlet.streaming()),
                Some(ports.outlet.keyframe_requests()),
            ),
            None => {
                tracing::warn!("carlife.video_source_taken action=heartbeat_only");
                (None, None, None, None, None, None, None)
            }
        };

    // Reads are their own task. A frame can be six hundred kilobytes and the
    // video tick fires while one is arriving, so the read cannot live inside a
    // `select!` that would drop it half way and lose the bytes it had taken.
    // The channel in between is what makes the tick safe to wait on.
    let (mut reader, writer) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<ChunkOrEnd>(4);
    let reading = tokio::spawn(async move {
        loop {
            let arriving = match frame::read_chunk(&mut reader).await {
                Ok(Some(chunk)) => ChunkOrEnd::Chunk(chunk),
                Ok(None) => ChunkOrEnd::End,
                Err(e) => ChunkOrEnd::Failed(e),
            };
            let last = !matches!(arriving, ChunkOrEnd::Chunk(_));
            if tx.send(arriving).await.is_err() || last {
                return;
            }
        }
    });

    let mut session = Session {
        writer,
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

    let outcome = loop {
        let deadline = session.next_tick;
        let prompt_idle = session.nav_deadline;
        tokio::select! {
            arriving = rx.recv() => match arriving {
                Some(ChunkOrEnd::Chunk(chunk)) => {
                    if let Err(e) = session.handle(chunk).await {
                        break Err(e);
                    }
                }
                Some(ChunkOrEnd::End) => break Ok(()),
                Some(ChunkOrEnd::Failed(e)) => break Err(e.into()),
                // The reader task is gone, and it only goes away when the
                // channel is closed, which only happens here.
                None => break Ok(()),
            },
            // A picture from the CarPlay side, written straight through. It is
            // not put on the tick: the phone's encoder decides how often frames
            // come, and holding them back to a schedule of our own would only
            // add delay. The queue it came from keeps the newest pictures and
            // drops older ones to do it, so what arrives here is never stale.
            frame = recv_video(&mut video) => {
                if let Err(e) = session.send_video(frame).await {
                    break Err(e);
                }
            },
            // A picture the queue had no room for went, so the ones behind it
            // cannot be decoded: the phone is asked to start again. The request
            // is what turns a burst of drops into one, and it is skipped when
            // there is no stream to ask on.
            _ = keyframe_requested(&mut keyframes) => session.request_keyframe().await,
            // The phone's sound, on the media channel. Written as it arrives,
            // like the pictures and for the same reason: the phone is what
            // decides when it plays.
            item = recv_media(&mut media) => match item {
                Some(item) => {
                    if let Err(e) = session.send_media(item).await {
                        break Err(e);
                    }
                }
                // The CarPlay side has gone; there is nothing left to play.
                None => media = None,
            },
            // The prompt, on the channel the car keeps for speech. Written as it
            // arrives for the same reason as the music, but the end of it is
            // also decided here: see `TTS_IDLE`.
            item = recv_navi(&mut navi) => match item {
                Some(item) => {
                    if let Err(e) = session.send_navi(item).await {
                        break Err(e);
                    }
                }
                // The CarPlay side has gone; there is nothing left to say.
                None => navi = None,
            },
            // The prompt has been quiet long enough that it is over. This is the
            // branch that puts the music back on a head unit that paused it.
            _ = prompt_idle_after(prompt_idle) => {
                if let Err(e) = session.close_navi().await {
                    break Err(e);
                }
            },
            // The voice channel: what the assistant says, and what the other end
            // of a call says. Written as it arrives, like the three above —
            // there is no idle timeout, because silence in a call is silence.
            item = recv_voice(&mut voice) => match item {
                Some(item) => {
                    if let Err(e) = session.send_voice(item).await {
                        break Err(e);
                    }
                }
                // The CarPlay side has gone; there is nothing left to say.
                None => voice = None,
            },
            // What the phone is playing, on the command channel. Written as it
            // arrives, like the three above: the phone is what decides when the
            // song changes, and what the car is told is the whole of what is
            // known, so a message says only what the phone has said.
            said = recv_playing(&mut playing) => match said {
                Some(item) => {
                    if let Err(e) = session.send_playing(item).await {
                        break Err(e);
                    }
                }
                // The CarPlay side has gone; the panel keeps what it was last
                // told, which is the last song there was.
                None => playing = None,
            },
            // A tap on the phone's icon for us. The phone shows that icon in
            // place of the car's own interface, so the car is told to show it.
            _ = ports.home.notified() => {
                if let Err(e) = session.send(GO_TO_DESKTOP, &[]).await {
                    break Err(e);
                }
            },
            // Only a tick moves the schedule forward, so a busy stream of
            // messages cannot starve the video channel.
            _ = tokio::time::sleep_until(deadline) => {
                if let Err(e) = session.tick().await {
                    break Err(e);
                }
                session.next_tick = Instant::now() + HEARTBEAT;
            }
            // Where the song is, which the car's bar reads. Its own schedule
            // rather than the video tick's: the two channels are told different
            // things and either may be idle while the other is not.
            _ = tokio::time::sleep_until(progress_at) => {
                if let Err(e) = session.send_progress().await {
                    break Err(e);
                }
                progress_at = Instant::now() + PROGRESS_PERIOD;
            }
            // Nothing from the car since the pipe opened, and the handshake
            // has not got as far as `up`. See `probe`.
            _ = tokio::time::sleep_until(probe_at), if !probed && !session.up => {
                probed = true;
                session.probe().await;
            }
        }
    };

    reading.abort();
    if video.is_some() {
        ports.outlet.return_video();
    }
    if let Some(rx) = media {
        ports.outlet.return_media(rx);
    }
    if let Some(rx) = navi {
        ports.outlet.return_navi(rx);
    }
    if let Some(rx) = voice {
        ports.outlet.return_voice(rx);
    }
    if let Some(rx) = playing {
        ports.outlet.return_playing(rx);
    }
    // The car has gone, and its position went with it: a phone still connected
    // to us would otherwise keep using the last place the car was.
    session.take_back_from_phone();
    if session.up {
        ports.delegate.session(false);
        tracing::info!("carlife.session_over action=close_carplay");
    }
    // A session that has ended is not one that is running, and the page has to
    // say so: an encoder left "running" after the car has gone is the one thing
    // on it that would be actively wrong rather than merely stale.
    session.status.with(|s| {
        s.carlife.session_up = false;
        s.carlife.encoding = false;
        // A fix belongs to the car it came from. Left behind, it would describe a
        // position this device no longer has any way of updating. The speed goes
        // with it, and for the same reason.
        s.carlife.gps = None;
        s.carlife.speed = None;
    });
    outcome
}

/// What the reader task hands over.
enum ChunkOrEnd {
    Chunk(frame::Chunk),
    End,
    Failed(std::io::Error),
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

struct Session<'a, W> {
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

impl<W: AsyncWrite + Unpin> Session<'_, W> {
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
        if chunk.channel != frame::CMD {
            self.other_channel(chunk).await;
            return Ok(());
        }
        let Some(message) = frame::decode(frame::CMD, &chunk.body) else {
            tracing::warn!(
                "carlife.command_dropped channel=cmd reason=decode_failed bytes={} body={}",
                chunk.body.len(),
                hex(&chunk.body)
            );
            return Ok(());
        };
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
                let gps = offered.iter().find(|info| info.module == proto::CAR_DATA_GPS);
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
                    let body =
                        proto::car_data_subscribe_start(proto::CAR_DATA_GPS, info.flag, 0);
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
                adopt_clock(speed.timestamp_ms);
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
                let fixed = self.settings.screen.fps.is_some() || self.channel_entry.preset.is_some();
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
                let answer: Vec<(i32, bool)> = asked.iter().map(|module| (*module, false)).collect();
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
            return Command::Touch([
                TouchContact { down: false, x, y },
                TouchContact::default(),
            ]);
        }
        let (x, y) = self.on_canvas(touch.x, touch.y);
        self.last_touch = Some((x, y));
        Command::Touch([
            TouchContact { down: true, x, y },
            TouchContact::default(),
        ])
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
        self.screen_in_force.map_or(
            (u32::from(u16::MAX), u32::from(u16::MAX)),
            |screen| (screen.width.max(1) as u32, screen.height.max(1) as u32),
        )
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
    /// The wait is bounded, and a write still queued when it runs out is left
    /// where it is: it goes out if the host ever reads, and until then it costs
    /// a blocking thread that nothing waits on.
    async fn probe(&mut self) {
        match tokio::time::timeout(PROBE_WAIT, self.send(VIDEO_HEARTBEAT, &[])).await {
            Ok(Ok(())) => tracing::info!("usb.probe result=written"),
            Ok(Err(e)) => tracing::warn!("usb.probe result=failed err={e:#}"),
            Err(_) => tracing::warn!(
                "usb.probe result=not_taken waited_ms={}",
                PROBE_WAIT.as_millis()
            ),
        }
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
            Media::Pcm {
                timestamp_ms,
                data,
            } => {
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
            Navi::Pcm {
                timestamp_ms,
                data,
            } => {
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
            Voice::Pcm {
                timestamp_ms,
                data,
            } => {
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
    async fn send_frame(&mut self, service_type: u32, timestamp_ms: u32, body: &[u8]) -> Result<()> {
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
        frame::write_chunk(&mut self.writer, channel, &message)
            .await
            .with_context(|| format!("write {service_type:#010x}"))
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
fn clock(epoch_ms: u64) -> String {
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

/// Whether the wall clock has been set from the car's stamp yet.
///
/// One is all there is: the board has no battery-backed clock, so it boots at
/// 1970, and every report after the first carries the same clock read a second
/// later rather than a better one.
static CLOCK_TAKEN: AtomicBool = AtomicBool::new(false);

/// What a stamp has to fall inside to be taken for a date, in milliseconds:
/// 2020-01-01 to 2100-01-01. A car that has not set its own clock sends
/// something near the epoch, and setting this board's clock there would date
/// every file it writes for the rest of the run.
const STAMP_FLOOR_MS: u64 = 1_577_836_800_000;
const STAMP_CEILING_MS: u64 = 4_102_444_800_000;

/// Sets the wall clock from a stamp the car put on one of its reports.
///
/// The first usable stamp is taken and the rest are ignored — the car repeats
/// the same time once a second, and there is nothing to correct it against. A
/// failure is reported once and not repeated: without the privilege to set the
/// clock it fails every second the car reports.
fn adopt_clock(epoch_ms: u64) {
    if !(STAMP_FLOOR_MS..=STAMP_CEILING_MS).contains(&epoch_ms)
        || CLOCK_TAKEN.swap(true, Ordering::Relaxed)
    {
        return;
    }
    // `as _` rather than `libc::time_t`: the alias is deprecated, and the
    // struct's own field is what the width comes from.
    let at = libc::timespec {
        tv_sec: (epoch_ms / 1_000) as _,
        tv_nsec: (epoch_ms % 1_000 * 1_000_000) as _,
    };
    // SAFETY: `at` is this function's own, and `CLOCK_REALTIME` is the clock
    // `clock_settime` is defined for.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &at) } == 0 {
        tracing::info!("carlife.clock.adopted source=car clock={}", clock(epoch_ms));
    } else {
        let e = std::io::Error::last_os_error();
        tracing::warn!("carlife.clock.adopt_failed clock={} err={e}", clock(epoch_ms));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::link::{Delegate, Input, Location};
    use crate::outlet::Outlet;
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

    /// What a session tells the host, for a test to read back.
    #[derive(Default)]
    struct Watched {
        sessions: Mutex<Vec<bool>>,
        screens: Mutex<Vec<(u32, u32, u32)>>,
        channels: Mutex<Vec<Option<String>>>,
    }

    impl Delegate for Watched {
        fn session(&self, up: bool) {
            self.sessions.lock().unwrap().push(up);
        }

        fn screen_named(&self, width: u32, height: u32, fps: u32) {
            self.screens.lock().unwrap().push((width, height, fps));
        }

        fn channel_id(&self, channel: Option<&str>) {
            self.channels.lock().unwrap().push(channel.map(str::to_string));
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
        fn press(
            &self,
            _command: Command,
        ) -> futures_util::future::BoxFuture<'_, std::io::Result<()>> {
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
        watched: &'a Watched,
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

        /// The car naming its channel and then asking who is there, answered the
        /// way a phone answers it: the verdict on that channel is one of the
        /// seven, and it arrives after `MD_INFO` rather than before it.
        async fn introduce(&mut self, channel: &str) -> frame::Message {
            self.introduce_as(channel, 3).await
        }

        /// The same, with the protocol the car announces named. It is the first
        /// thing a car says, and it decides whether the car is asked which of
        /// its own data it can report — so a car below 3 has no such message
        /// between the features and the module report.
        async fn introduce_as(&mut self, channel: &str, major: i32) -> frame::Message {
            let mut version = Vec::new();
            proto::put_int(&mut version, 1, major);
            proto::put_int(&mut version, 2, 0);
            self.send(HU_PROTOCOL_VERSION, &version).await;
            self.expect(MATCH_STATUS).await;

            self.send(HU_STATISTIC_INFO, &statistics(channel)).await;
            self.send(HU_INFO, &[]).await;

            self.expect(FOREGROUND).await;
            self.expect(MD_INFO).await;
            self.expect(SCREEN_ON).await;
            let verdict = self.expect(MD_AUTHEN_RESULT).await;
            self.expect(FEATURE_CONFIG_REQUEST).await;
            if major > 2 {
                self.expect(CAR_DATA_SUBSCRIBE).await;
            }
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
        }

        async fn handshake(&mut self, asked: proto::VideoEncoderInfo) {
            self.handshake_on("20062100", asked, asked).await;
        }

        async fn start_the_encoder(&mut self) {
            self.send(HU_VIDEO_ENCODER_START, &[]).await;
            self.expect(FOREGROUND).await;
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &Machine::default(),
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, tapping, Arc::new(Report::new()), no_location());
        run(
            device,
            &Machine::default(),
            None,
            &ports,
        )
        .await
            .expect("the session ends cleanly");

        let message = car.await.expect("the car saw it");
        assert!(message.body.is_empty(), "the command carries no body");
    }

    #[tokio::test]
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            auth::Signer::from_pem(&pem),
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), status.clone(), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
            assert_eq!(answer.body, proto::data_subscribe_done(&[(0, false), (1, false)]));

            // And a module neither side has a name for is not one to claim
            // either.
            let answer = car.ask(&[7]).await;
            assert_eq!(answer.body, proto::data_subscribe_done(&[(7, false)]));
        });

        let watched = Watched::default();
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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

    /// A car that speaks protocol 2 is not asked which of its own data it can
    /// report: that question arrived with 3. What it reports anyway is read all
    /// the same, because nothing that takes a report is behind having asked.
    #[tokio::test]
    async fn a_car_below_protocol_three_is_not_asked_for_its_data_but_is_heard() {
        let cfg = Machine::default();
        let (device, pipe) = tokio::io::duplex(64 * 1024);
        let status = Arc::new(Report::new());
        let reported = status.clone();

        let car = tokio::spawn(async move {
            let mut car = Car { pipe };
            // The introduction expects no `CAR_DATA_SUBSCRIBE` between the
            // features and the module report, which is the assertion: it would
            // have arrived there.
            car.introduce_as("20062100", 2).await;

            // A car that reports regardless, which is the other half: the
            // position reaches the page, and so does the speed.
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
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), location.clone());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), location.clone());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
        .await
        .expect("the session ends cleanly");
        car.await.unwrap();

        let said = location.said();
        assert!(said.contains(",0,00,"), "the fix quality is none: {said}");
        assert!(said.contains(",V,"), "and RMC says the same: {said}");
        assert!(!said.contains("3019.0728"), "and no position is left: {said}");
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), location.clone());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
        .await
        .expect("the session ends cleanly");
        car.await.unwrap();

        let said = location.said();
        assert!(said.contains(",0,00,"), "the position was taken back: {said}");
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(outlet.clone(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        let ports = ports(quiet(), &watched, home(), Arc::new(Report::new()), no_location());
        run(
            device,
            &cfg,
            None,
            &ports,
        )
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
        assert_eq!(
            command_for(KEY_SELECTOR_PREVIOUS),
            Some(Command::Wheel(-1))
        );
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
}

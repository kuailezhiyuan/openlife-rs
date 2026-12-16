//! One mobile-device session. The peer speaks first. Transport backends
//! supply complete messages, whether the channels share a pipe or not.
//!
//! A valid VERSION starts the phone greeting and schedules the module report.
//! Statistics trigger the channel verdict, feature request and vehicle subscription.
//! The session behavior can select an alternate order before connection.
//!
//! * **Touch and panel keys go one way.** They arrive on the sixth channel and
//!   are turned into the commands the CarPlay side already knows how to send;
//!   nothing comes back the other way.
//!
//! The car's authentication challenge is answered, and the car is judged in turn,
//! by `auth`; what that needs and what happens without it is documented there.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use openlife_proto::auth;
use openlife_proto::media::{Media, Navi};
use openlife_proto::now_playing::{NowPlaying, Track};
use openlife_proto::service::{VIDEO_DATA, VIDEO_HEARTBEAT};
use openlife_proto::transport::{Multiplexed, Sender, Transport};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

pub(crate) mod assistant;
mod audio;
pub(crate) mod behavior;
pub(crate) mod call;
mod gps;
pub(crate) mod handshake;
mod inbound;
mod music;
pub(crate) mod panel;
mod sched;
mod subscriptions;
mod tts;
pub(crate) mod video;
pub(crate) mod voice;
mod writes;

use audio::Audio;
use behavior::{HostCommand, SessionBehavior};
#[cfg(test)]
use music::position_at;
use music::Playhead;
use panel::TouchParser;
pub(crate) use sched::serve;
use writes::Writes;

use crate::link::{Location, Ports, SessionState};
use crate::machine::{ChannelEntry, Machine};
use crate::outlet::Video;
use crate::report::Report;
use crate::{frame, names, proto};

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

/// How long silence on the navigation channel may last before the car is told
/// the prompt is over.
///
/// The phone does not always tear a prompt's stream down when it stops speaking,
/// and a head unit that took the channel up keeps the music down until it hears
/// `MSG_NAVI_TTS_END` — so silence is the only evidence there is that the end is
/// not coming. Long enough not to cut a sentence in two at the pause between two
/// of them, short enough that the music comes back before anyone wonders why it
/// stopped.
const TTS_REPLY_HOLD: Duration = Duration::from_millis(1500);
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

// Order the independent navigation feed against FIFO admission, even while
// a previous module write prevents the session from polling host commands.
#[derive(Debug, Default)]
struct NaviLane {
    rx: Option<mpsc::Receiver<Navi>>,
    pending_starts: usize,
    // Only the first Finish following a Start cuts off older navigation.
    discard_on_finish: bool,
}

impl NaviLane {
    async fn recv(shared: &Mutex<Self>) -> Option<Navi> {
        std::future::poll_fn(|cx| {
            let mut lane = shared.lock().unwrap();
            if lane.pending_starts == 0 {
                if let Some(rx) = &mut lane.rx {
                    return rx.poll_recv(cx);
                }
            }
            std::task::Poll::Pending
        })
        .await
    }

    fn discard(&mut self) {
        if let Some(rx) = &mut self.rx {
            for _ in 0..rx.len() {
                rx.try_recv().expect("navigation receiver is locked");
            }
        }
    }
}

// Dropping the session returns its receivers even if handles survive.
struct Feeds<'a> {
    outlet: &'a crate::outlet::Outlet,
    video: Option<Arc<Video>>,
    media: Option<mpsc::Receiver<(Instant, Media)>>,
    navi: Arc<Mutex<NaviLane>>,
    playing: Option<mpsc::Receiver<NowPlaying>>,
}

impl Drop for Feeds<'_> {
    fn drop(&mut self) {
        if let Some(rx) = self.media.take() {
            self.outlet.return_media(rx);
        }
        if let Some(rx) = self.navi.lock().unwrap().rx.take() {
            self.outlet.return_navi(rx);
        }
        if let Some(rx) = self.playing.take() {
            self.outlet.return_playing(rx);
        }
        // Taking video grants access to all feeds. Release that gate last.
        if self.video.is_some() {
            self.outlet.return_video();
        }
    }
}

impl<W: Sender> Drop for Session<'_, W> {
    fn drop(&mut self) {
        // The car has gone, and its position went with it: a phone still connected
        // to us would otherwise keep using the last place the car was.
        self.take_back_from_phone();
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
        // Both the close waiter and session(false) may reconnect immediately.
        self.feeds = None;
        self.host_rx.close();
        if self.up {
            self.ports.delegate.session(false);
            tracing::info!("carlife.session_over action=close_carplay");
        }
    }
}

/// A point on a picture `(width, height)`, clamped: a point outside it is not on
/// it, and a phone given one outside the canvas has nowhere to put it.
pub(crate) fn clamped(x: i32, y: i32, (width, height): (u32, u32)) -> (u16, u16) {
    let width = width.max(1) as i32;
    let height = height.max(1) as i32;
    (x.clamp(0, width - 1) as u16, y.clamp(0, height - 1) as u16)
}

// The first PCM remains in the transaction queue until NAVI is ready.
enum Prompt {
    Closed,
    Waiting,
    Writing,
    Playing {
        deadline: Instant,
        tail_rate: Option<u32>,
    },
    Call,
}

enum Encoder {
    Stopped,
    Playing(Instant),
    Paused(Instant),
}

struct Session<'a, W: Sender> {
    behavior: Box<dyn SessionBehavior>,
    host_rx: mpsc::Receiver<HostCommand>,
    writes: Writes,
    audio: Audio,
    streaming: watch::Receiver<bool>,
    feeds: Option<Feeds<'a>>,
    subscriptions: subscriptions::State,
    set_clock: Option<fn(u64)>,
    writer: W,
    settings: &'a Machine,
    /// Everything the session needs from the program it runs in.
    ports: &'a Ports<'a>,
    /// When the video channel last carried anything at all. With pictures
    /// arriving on their own clock, this is what decides whether the heartbeat
    /// still has a job to do.
    channel_touched: Option<Instant>,
    /// Repeated INIT replays the first reply even after a rate change.
    init_format: Option<proto::VideoEncoderInfo>,
    current_fps: i32,
    /// What the channel table says about the screen behind this car's number,
    /// once that number has arrived: the size the phone is asked for, when the
    /// table preconfigures one. Nothing has been said yet, so nothing is assumed
    /// but the default.
    channel_entry: ChannelEntry,
    encoder: Encoder,
    /// Paused VIDEO_DATA uses the session clock, independent of each START.
    session_start: Instant,
    awaiting_idr: bool,
    /// The format the car has been told the media channel's samples are in, once
    /// it has been told. A stream that opens with the same one is not worth a
    /// second message: nothing about it has changed.
    media_format: Option<(u32, u16)>,
    /// The same for the navigation channel, and kept past the end of a prompt:
    /// the next one announces its player again, and the format it announces is
    /// the one the phone last said, not one to be worked out twice.
    navi_format: Option<(u32, u16)>,
    prompt: Prompt,
    /// Owner of the last confirmed MIC_START, until MIC_END completes.
    recording: Option<voice::MicOwner>,
    notified_state: SessionState,
    /// Last VR module status, independent of capture.
    vr_module: i32,
    /// Last navigation status queued before the initial module snapshot.
    navi_module: i32,
    /// What the phone has said about the song that is playing, folded together.
    /// It describes one attribute per update and the car's message is the whole
    /// song, so this is what the two are reconciled through.
    track: Track,
    /// The cover art that belongs to `track`, once the phone has sent it. Held
    /// apart from the track because it arrives as a file of its own, after the
    /// update that named the song and names none itself.
    art: Option<Vec<u8>>,
    art_dirty: bool,
    /// Where in the song it is playing, as of the moment the phone said so.
    playhead: Option<Playhead>,
    /// The position the car was last given, so a bar that has stopped moving is
    /// not told the same number every second.
    progress_sent: Option<u32>,
    /// The HU has received music PCM, or still owns a player whose format
    /// was retired by Bluetooth. Either case needs STOP before call playback.
    media_streaming: bool,
    /// The same identity is used for MD_INFO and every MD5 challenge.
    identity: proto::MobileIdentity,
    /// Only RSA challenges need a signer.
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
    modules_due: Option<(Instant, Vec<i32>)>,
    up: bool,
    car_channel: Option<String>,
    car_version: Option<(i32, i32)>,
    /// The iAP2 side's sending half, shared with whichever session is up: a
    /// position only reaches the phone through it.
    location: Arc<dyn Location>,
    next_tick: Instant,
    touch: TouchParser,
    /// Where the status page reads this session from. Reported to and never
    /// read back through the host report.
    status: Arc<Report>,
}

impl<W: Sender> Session<'_, W> {
    fn notify_state_changed(&mut self) {
        let state = SessionState {
            video_active: matches!(self.encoder, Encoder::Playing(_)),
            microphone_active: self.recording.is_some(),
            prompt_active: !matches!(self.prompt, Prompt::Closed),
        };
        if state != self.notified_state {
            self.notified_state = state;
            self.ports.delegate.state_changed(state);
        }
    }

    /// One message out on the channel encoded in its service ID.
    async fn send(&mut self, service_type: u32, body: &[u8]) -> Result<()> {
        self.send_frame(service_type, 0, body).await
    }

    async fn send_frame(&mut self, service: u32, timestamp: u32, body: &[u8]) -> Result<()> {
        let Some(chunk) = outgoing(service, timestamp, body) else {
            return Ok(());
        };
        match self.writer.send(chunk).await {
            Err(error)
                if matches!(service, VIDEO_HEARTBEAT | VIDEO_DATA)
                    && error.kind() == std::io::ErrorKind::WouldBlock =>
            {
                tracing::warn!(%error, "carlife.video.heartbeat_queue_full");
                Ok(())
            }
            result => result.with_context(|| format!("write {service:#010x}")),
        }
    }
}

/// Oversized payloads would desynchronize the peer's decoder. Drop the
/// entire message before framing it, without terminating the connection.
fn outgoing(service: u32, timestamp: u32, body: &[u8]) -> Option<frame::Chunk> {
    let channel = service >> 16;
    let cap = frame::max_body(channel);
    if body.len() > cap as usize {
        tracing::warn!(service = %names::ServiceType(service), bytes = body.len(), cap, "carlife.msg.oversize");
        return None;
    }
    Some(frame::Chunk {
        channel,
        body: frame::encode(channel, service, timestamp, body),
    })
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
#[path = "../../tests/session/mod.rs"]
mod tests;

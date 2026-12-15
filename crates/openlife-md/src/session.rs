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

use openlife_proto::transport::{Multiplexed, Receiver, Sender, Transport, WriteCompletion};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use futures_util::{future::Either, stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::channels::ChannelEntry;
use crate::gps;
pub(crate) mod audio;
pub(crate) mod behavior;
pub(crate) mod call;
mod call_io;
pub(crate) mod handshake;
use handshake::HandshakeEvent;
mod media;
#[cfg(test)]
use media::position_at;
use media::Playhead;
mod subscriptions;
pub(crate) mod video;
mod writes;
use crate::link::{Event, Location, SessionState};
use crate::machine::Machine;
use crate::outlet::{Frame, Video};
use crate::panel::{PanelInput, TouchParser};
use crate::ports::Ports;
use crate::report::{Geometry, Physical, Report, Statistic};
use behavior::{
    HostCommand, KeyframeReason, NavigationStatus, SessionAction, SessionBehavior, SessionEvent,
    SessionHandle, VideoEncoderState,
};
use openlife_proto::auth;
use openlife_proto::media::{Media, Navi, Voice};
use openlife_proto::now_playing::{NowPlaying, Track};
use openlife_proto::press::{Command, PHONE_DROP, PHONE_HOOK_SWITCH, PHONE_MUTE};
use openlife_proto::{frame, names, proto};
use writes::{Pending, Writes};

use openlife_proto::service::*;

use openlife_proto::input::*;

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
    // A panel that has just been plugged in has no song on it: what the last
    // session was showing belongs to a car that is no longer here, and the page
    // would otherwise go on showing it.
    ports.report.song_cleared();
    ports.report.with(|s| {
        let car = &mut s.carlife;
        car.protocol = None;
        car.statistic = None;
        car.channel_legal = None;
        car.challenge = None;
        car.challenge_answered = None;
        car.accepted = None;
    });
    // Claim the queue and its drop notifications together on each connection.
    let outlet = &ports.outlet;
    let (video, mut keyframes) = outlet.take_video_with_requests().unzip();
    if video.is_none() {
        tracing::warn!("carlife.video_source_taken action=heartbeat_only");
    }
    let feeds = Feeds {
        outlet,
        media: video.as_ref().and_then(|_| outlet.take_session_media()),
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

    let behavior = ports.delegate.behavior();
    let (handle, host_rx) = SessionHandle::channel();
    let mut session = Session {
        feeds: Some(feeds),
        host_rx,
        writes: Writes::default(),
        calls: call_io::Calls::default(),
        streaming: outlet.streaming(),
        subscriptions: subscriptions::State::new(behavior.subscriptions()),
        behavior,
        writer,
        set_clock,
        settings,
        ports,
        channel_touched: None,
        init_format: None,
        current_fps: FALLBACK.2,
        channel_entry: ChannelEntry::default(),
        encoder: Encoder::Stopped,
        session_start: Instant::now(),
        awaiting_idr: false,
        media_format: None,
        navi_format: None,
        prompt: Prompt::Closed,
        voice_format: None,
        voice_open: false,
        recording: None,
        notified_state: SessionState::default(),
        vr_module: proto::MODULE_IDLE,
        navi_module: proto::NAVI_IDLE,
        track: Track::default(),
        art: None,
        art_dirty: false,
        // Nothing is known about where the song is until the phone says, and
        // the channel has carried nothing until the first sample goes out.
        playhead: None,
        progress_sent: None,
        media_streaming: false,
        identity: ports.delegate.mobile_identity(settings),
        modules_due: None,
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
        car_channel: None,
        up: false,
        location: ports.location.clone(),
        touch: TouchParser::default(),
        status: ports.report.clone(),
    };

    session.configure_video_queue();
    ports.delegate.connected(handle);
    session.observe_stream().await?;

    // A car that has configured the pipe and then said nothing is either one
    // that never opened it or one that is waiting for this side to speak first,
    // and from here the two look the same: a read that waits for ever. One
    // frame tells them apart — see `probe` — and only where the car has been
    // quiet long enough that there is nothing else it could be doing.
    let mut probe_sleep = std::pin::pin!(tokio::time::sleep_until(Instant::now() + PROBE_QUIET));
    let mut probed = false;

    // The panel's bar is on a schedule of its own: it is the media channel's
    // clock rather than the video one's, and a session whose picture is paused
    // still has a song playing behind the panel.
    let mut progress_sleep =
        std::pin::pin!(tokio::time::sleep_until(Instant::now() + PROGRESS_PERIOD));
    let mut modules_sleep = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let mut modules_armed: Option<Instant> = None;
    let mut plugin_sleep = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let mut plugin_armed: Option<Instant> = None;
    let mut prompt_sleep = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let mut prompt_armed: Option<Instant> = None;
    let mut video_sleep = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let mut video_armed: Option<Instant> = None;

    let mut sched = LoopSchedule::new();

    loop {
        // Continue a call handoff only after the dependent local writes finish.
        // Incoming HU traffic and unrelated lanes still run during TCP stalls.
        if session.calls.pending() {
            session.advance_call().await?;
        }
        let prompt_idle = match session.prompt {
            Prompt::Playing { deadline } => Some(deadline),
            _ => None,
        };
        let modules_due = session.modules_due.as_ref().map(|(at, _)| *at);
        let plugin_deadline = session.behavior.next_deadline().map(Instant::from_std);
        sync_timer(modules_sleep.as_mut(), &mut modules_armed, modules_due);
        sync_timer(plugin_sleep.as_mut(), &mut plugin_armed, plugin_deadline);
        sync_lazy_timer(prompt_sleep.as_mut(), &mut prompt_armed, prompt_idle);
        sync_lazy_timer(
            video_sleep.as_mut(),
            &mut video_armed,
            session.video_deadline(),
        );

        let guards = sched.step(&session, plugin_deadline, modules_due);
        let feeds = session.feeds.as_mut().expect("live session owns its feeds");
        tokio::select! {
            biased;
            changed = session.streaming.changed() => {
                changed.context("screen stream publisher disconnected")?;
                session.observe_stream().await?;
            }
            steps = Pending::finish(&mut session.writes.greeting) => {
                session.run_handshake(steps?).await?;
            }
            written = Pending::finish(&mut session.writes.audio) => {
                session.audio_written(written?).await?;
            }
            written = Pending::finish(&mut session.writes.module) => {
                written?;
                session.flush_actions().await?;
            }
            written = Pending::finish(&mut session.writes.tts_end) => {
                written?;
                session.notify_state_changed();
                session.dispatch(SessionEvent::TtsEnded).await?;
            }
            _ = &mut modules_sleep, if modules_armed.is_some() => {
                modules_armed = None;
                session.initial_modules().await?;
                session.dispatch(SessionEvent::Ready).await?;
            }
            arriving = incoming.next(), if guards.allow_incoming => match arriving {
                Some(Ok(chunk)) => {
                    sched.on_incoming(&session, guards.due, guards.poll_host);
                    session.handle(chunk).await?;
                }
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(()),
            },
            command = recv_host(&mut sched.waiting_host, &mut session.host_rx), if guards.allow_host => {
                sched.on_host(guards.due);
                match command {
                    // A snapshot repeating VR_RUNNING can restart capture during a reply.
                    Some(command @ (HostCommand::Navigation(_) | HostCommand::Assistant(_) | HostCommand::Call(_))) if modules_due.is_some() => {
                        sched.waiting_host = Some(command);
                    }
                    Some(HostCommand::Call(command)) => {
                        session.call_command(command, &mut sched.assistant_active).await?;
                    }
                    Some(HostCommand::Assistant(_)) if guards.in_call => {
                        tracing::debug!("carlife.voice_dropped reason=call_active");
                    }
                    Some(HostCommand::Assistant(intent)) => {
                        let ending = matches!(intent, audio::AssistantCommand::End);
                        let writes = session.behavior.assistant(intent);
                        if writes.iter().all(audio::AudioCommand::validate) {
                            if ending || !writes.is_empty() {
                                sched.assistant_active = !ending;
                            }
                            if !writes.is_empty() {
                                session.start_audio(writes).await?;
                            }
                        }
                    }
                    Some(HostCommand::Navigation(nav)) => {
                        session.dispatch(SessionEvent::Host(nav)).await?;
                    }
                    None => {
                        sched.host_open = false;
                        session
                            .call_command(crate::CallCommand::End, &mut sched.assistant_active)
                            .await?;
                    }
                }
            }
            _ = &mut plugin_sleep, if plugin_armed.is_some() && !guards.defer_tick => {
                // A command may have arrived while the timer slept and
                // the blocked FIFO was not being polled.
                if !guards.blocked_host || session.host_rx.is_empty() {
                    plugin_armed = None;
                    sched.on_tick();
                    let video_queue_empty = feeds.video.as_ref().is_none_or(|v| v.snapshot().queued_frames == 0);
                    if session.streaming.has_changed()? {
                        session.observe_stream().await?;
                    }
                    session.dispatch(SessionEvent::Tick { video_queue_empty }).await?;
                }
            }
            // Confirm TCP writes independently so a slow socket blocks only its lane.
            written = Pending::finish(&mut session.writes.media) => written?,
            written = Pending::finish(&mut session.writes.idr) => {
                let video = feeds.video.as_ref().expect("IDR requires a video queue");
                if let Some(covers_loss) = video.confirm_idr(written?) {
                    session.awaiting_idr = false;
                    if covers_loss {
                        session.dispatch(SessionEvent::VideoIdrSent).await?;
                    }
                }
            }
            // A picture the queue had no room for went, so the ones behind it
            // cannot be decoded: the phone is asked to start again. The request
            // coalesces a burst of drops. The built-in handler skips requests
            // when there is no stream to ask on.
            _ = keyframe_requested(&mut keyframes) => {
                if feeds.video.as_ref().expect("video queue owns requests").take_keyframe_demand() {
                    session.request_keyframe(KeyframeReason::QueueDrop).await?;
                }
            }
            // Track changes and playback controls use the command lane.
            said = recv_feed(feeds.playing.as_mut()) => match said {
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
            _ = &mut video_sleep, if video_armed.is_some() => {
                video_armed = None;
                let now = Instant::now();
                if let Some(target) = session.video_deadline() {
                    if target <= now {
                        session.tick().await?;
                        session.next_tick = Instant::now() + HEARTBEAT;
                    } else {
                        video_armed = Some(target);
                        video_sleep.as_mut().reset(target);
                    }
                }
            }
            // Where the song is, which the car's bar reads. Its own schedule
            // rather than the video tick's: the two channels are told different
            // things and either may be idle while the other is not.
            _ = &mut progress_sleep => {
                session.send_progress().await?;
                progress_sleep.as_mut().reset(Instant::now() + PROGRESS_PERIOD);
            }
            // No version has been accepted since the pipe opened. See `probe`.
            _ = &mut probe_sleep, if !probed && session.car_version.is_none() && !session.up => {
                probed = true;
                session.probe().await?;
            }
            _ = &mut prompt_sleep, if prompt_armed.is_some() => {
                prompt_armed = None;
                if let Prompt::Playing { deadline } = session.prompt {
                    if deadline <= Instant::now() {
                        session.close_navi().await?;
                    } else {
                        prompt_armed = Some(deadline);
                        prompt_sleep.as_mut().reset(deadline);
                    }
                }
            }
            // P2L gives speech priority over bulk traffic. Let Ch4 and
            // ordinary Ch5 both progress even when the other stays ready.
            speech = next_pair(
                recv_feed(feeds.navi.as_mut().filter(|_| guards.allow_navi)),
                recv_feed(feeds.voice.as_mut().filter(|_| guards.allow_voice)),
                sched.prefer_navi,
            ) => match speech {
                Either::Left(Some(item)) => {
                    sched.prefer_navi = false;
                    session.send_navi(item).await?;
                }
                Either::Right(Some(item)) => {
                    sched.prefer_navi = true;
                    session.send_voice(item).await?;
                }
                Either::Left(None) => {
                    feeds.navi = None;
                    session.close_navi().await?;
                }
                Either::Right(None) => feeds.voice = None,
            },
            // Box MdMain.writeLoop: alternate music and video, polling
            // control and speech again before each new selection.
            next = next_pair(
                recv_feed(feeds.media.as_mut().filter(|_| guards.allow_music)),
                recv_video(feeds.video.as_ref().filter(|_| guards.allow_video)),
                sched.prefer_music,
            ) => match next {
                Either::Left(Some((queued_at, item))) => {
                    let max_age = session.behavior.media_max_age();
                    // A discarded packet does not consume music's turn.
                    if matches!(item, Media::Pcm { .. }) && max_age.is_some_and(|limit| queued_at.elapsed() > limit) {
                        tracing::debug!(age_ms = queued_at.elapsed().as_millis(), "carlife.media_expired");
                    } else {
                        sched.prefer_music = false;
                        let confirm = match item {
                            Media::Ended => {
                                sched.waiting_host.is_some()
                                    || !session.host_rx.is_closed()
                                    || !session.host_rx.is_empty()
                            }
                            _ => max_age.is_some(),
                        };
                        session.send_media(item, confirm).await?;
                    }
                }
                Either::Left(None) => feeds.media = None,
                Either::Right((generation, frame)) => {
                    if session.streaming.has_changed()? {
                        session.observe_stream().await?;
                    }
                    if outlet.video_generation() == generation {
                        sched.prefer_music = true;
                        session.writes.idr = session.send_video(frame).await?.map(|write| Pending::idr(write, generation));
                    }
                }
            },
            // Nothing else was ready. Resume reading the HU immediately.
            _ = std::future::ready(()), if guards.yield_input => {}
        }
    }
}

const INPUT_QUOTA: usize = 8;

struct LoopSchedule {
    incoming_run: usize,
    incoming_due: usize,
    host_due: usize,
    inbound_while_waiting: usize,
    waiting_host: Option<HostCommand>,
    host_open: bool,
    assistant_active: bool,
    prefer_navi: bool,
    prefer_music: bool,
}

struct StepGuards {
    in_call: bool,
    poll_host: bool,
    due: bool,
    blocked_host: bool,
    defer_tick: bool,
    yield_input: bool,
    allow_incoming: bool,
    allow_host: bool,
    allow_video: bool,
    allow_music: bool,
    allow_navi: bool,
    allow_voice: bool,
}

impl LoopSchedule {
    fn new() -> Self {
        Self {
            incoming_run: 0,
            incoming_due: 0,
            host_due: 0,
            inbound_while_waiting: 0,
            waiting_host: None,
            host_open: true,
            assistant_active: false,
            prefer_navi: true,
            prefer_music: true,
        }
    }

    fn step<W: Sender>(
        &mut self,
        session: &Session<'_, W>,
        plugin_deadline: Option<Instant>,
        modules_due: Option<Instant>,
    ) -> StepGuards {
        let in_call = session.calls.owns_audio();
        // A delayed INIT may need a Tick to unblock the call FIFO itself.
        let waiting_prompt = in_call
            && matches!(
                session.prompt,
                Prompt::CallPending | Prompt::Buffered { .. }
            );
        let poll_host = self.host_open
            && session.up
            && (self.waiting_host.is_none() || modules_due.is_none())
            && !session.calls.pending()
            && !waiting_prompt
            && !(in_call && session.writes.tts_end.is_some())
            && session.writes.greeting.is_none()
            && session.writes.audio.is_none()
            && session.writes.module.is_none();
        // Count only inputs processed while the timer is due. Traffic before
        // the deadline must not use up the budget for a queued STOP or cancel.
        let due = plugin_deadline.is_some_and(|at| at <= Instant::now());
        if !due {
            self.incoming_due = 0;
            self.host_due = 0;
        }
        // A queued host cancellation is still ahead of Tick while the
        // preceding FIFO write is pending. Its completion wakes this loop.
        let host_waiting = self.waiting_host.is_some() || !session.host_rx.is_empty();
        let blocked_host =
            !poll_host && !waiting_prompt && session.up && self.host_due < INPUT_QUOTA;
        let defer_tick = blocked_host && host_waiting;
        // Continuous HU input must yield to outgoing feeds. A queued host
        // command or due Tick has its own STOP budget above and stays first.
        let yield_input = self.incoming_run == INPUT_QUOTA
            && !(poll_host && host_waiting)
            && (!due || defer_tick);
        if self.incoming_run == INPUT_QUOTA {
            self.incoming_run = 0;
        }
        StepGuards {
            in_call,
            poll_host,
            due,
            blocked_host,
            defer_tick,
            yield_input,
            allow_incoming: !yield_input
                && (defer_tick || self.incoming_due < INPUT_QUOTA)
                && (!poll_host || self.inbound_while_waiting < INPUT_QUOTA),
            allow_host: poll_host && self.host_due < INPUT_QUOTA,
            allow_video: session.writes.idr.is_none(),
            allow_music: !in_call && session.writes.media.is_none(),
            allow_navi: !in_call
                && session.writes.tts_end.is_none()
                && !matches!(session.prompt, Prompt::Buffered { .. }),
            allow_voice: !in_call && !self.assistant_active && session.writes.audio.is_none(),
        }
    }

    fn on_incoming<W: Sender>(&mut self, session: &Session<'_, W>, due: bool, poll_host: bool) {
        self.incoming_run += 1;
        self.incoming_due += usize::from(due);
        if poll_host && (self.waiting_host.is_some() || !session.host_rx.is_empty()) {
            self.inbound_while_waiting += 1;
        }
    }

    fn on_host(&mut self, due: bool) {
        self.host_due += usize::from(due);
        self.inbound_while_waiting = 0;
    }

    fn on_tick(&mut self) {
        self.incoming_due = 0;
        self.host_due = 0;
    }
}

fn sync_timer(
    sleep: std::pin::Pin<&mut tokio::time::Sleep>,
    armed: &mut Option<Instant>,
    target: Option<Instant>,
) {
    if *armed != target {
        *armed = target;
        if let Some(at) = target {
            sleep.reset(at);
        }
    }
}

fn sync_lazy_timer(
    sleep: std::pin::Pin<&mut tokio::time::Sleep>,
    armed: &mut Option<Instant>,
    target: Option<Instant>,
) {
    match (*armed, target) {
        (None, Some(at)) => {
            *armed = Some(at);
            sleep.reset(at);
        }
        (Some(cur), Some(at)) if at < cur => {
            *armed = Some(at);
            sleep.reset(at);
        }
        (Some(_), None) => {
            *armed = None;
        }
        _ => {}
    }
}

async fn recv_host(
    waiting: &mut Option<HostCommand>,
    rx: &mut mpsc::Receiver<HostCommand>,
) -> Option<HostCommand> {
    match waiting.take() {
        Some(command) => Some(command),
        None => rx.recv().await,
    }
}

// Dropping a session future (for example on shutdown) must release the
// receivers too, so a reconnect can use the same Ports.
struct Feeds<'a> {
    outlet: &'a crate::outlet::Outlet,
    video: Option<Arc<Video>>,
    media: Option<mpsc::Receiver<(Instant, Media)>>,
    navi: Option<mpsc::Receiver<Navi>>,
    voice: Option<mpsc::Receiver<Voice>>,
    playing: Option<mpsc::Receiver<NowPlaying>>,
}

impl Drop for Feeds<'_> {
    fn drop(&mut self) {
        if let Some(rx) = self.media.take() {
            self.outlet.release_media(rx);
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

/// Standard media controls take precedence over profile mappings.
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

/// Poll the preferred lane first without waiting for it or prefetching
/// from the other lane. Only the selected item leaves its queue.
async fn next_pair<A, B>(
    left: impl std::future::Future<Output = A>,
    right: impl std::future::Future<Output = B>,
    prefer_left: bool,
) -> Either<A, B> {
    if prefer_left {
        tokio::select! {
            biased;
            item = left => Either::Left(item),
            item = right => Either::Right(item),
        }
    } else {
        tokio::select! {
            biased;
            item = right => Either::Right(item),
            item = left => Either::Left(item),
        }
    }
}

async fn recv_video(video: Option<&Arc<Video>>) -> (usize, Frame) {
    match video {
        Some(video) => video.recv_tagged().await,
        None => std::future::pending().await,
    }
}

/// Wait for a request the video queue made when it had to drop a picture.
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

/// An unclaimed feed stays out of the select loop.
async fn recv_feed<T>(feed: Option<&mut mpsc::Receiver<T>>) -> Option<T> {
    match feed {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

// While a behavior defers INIT, keep just the first PCM frame here and
// leave subsequent frames in the bounded Ch4 feed.
enum Prompt {
    Closed,
    Buffered { timestamp_ms: u32, data: Vec<u8> },
    Playing { deadline: Instant },
    // Call silence has no prompt deadline. The host explicitly ends the call.
    CallPending,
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
    calls: call_io::Calls,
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
    /// The format the car has been told the voice channel's samples are in. Only
    /// the downlink's format is announced: the microphone goes back up at a rate
    /// the car fixed and the phone agreed to separately.
    voice_format: Option<(u32, u16)>,
    /// Whether the car currently has a voice player open, which is what
    /// `MSG_VR_STOP` closes. Unlike a prompt there is no idle timeout: silence
    /// in a call is silence, not the end of one.
    voice_open: bool,
    /// Owner of the last confirmed MIC_START, until MIC_END completes.
    recording: Option<audio::MicOwner>,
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
    fn notify_state_changed(&mut self) {
        let state = SessionState {
            video_active: matches!(self.encoder, Encoder::Playing(_)),
            microphone_active: self.recording.is_some(),
            prompt_active: !matches!(self.prompt, Prompt::Closed) || self.writes.tts_end.is_some(),
        };
        if state != self.notified_state {
            self.notified_state = state;
            self.ports.delegate.state_changed(state);
        }
    }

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
        if chunk.channel == frame::VEHICLE && !is_vehicle_data(message.service_type) {
            self.unknown(&chunk, Some(message.service_type), "unhandled_vehicle_data");
            return Ok(());
        }
        if !frame::from_car(message.service_type) {
            self.unknown(&chunk, Some(message.service_type), "direction_bit_clear");
            return Ok(());
        }

        if is_vehicle_data(message.service_type) {
            if let Some(data) = crate::VehicleData::decode(message.service_type, &message.body) {
                self.ports.delegate.event(Event::Vehicle {
                    channel: chunk.channel,
                    timestamp_ms: message.timestamp_ms,
                    data,
                });
            } else {
                tracing::warn!(service = message.service_type, "incomplete vehicle event");
            }
            // Legacy location and speed reports also accept partial fixes.
            if !matches!(message.service_type, HU_CAR_GPS | HU_CAR_VELOCITY) {
                return Ok(());
            }
        }
        match message.service_type {
            HU_PROTOCOL_VERSION => {
                self.handshake(HandshakeEvent::Version {
                    body: &message.body,
                    previous: self.car_version,
                })
                .await?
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
                self.handshake(HandshakeEvent::HuInfo {
                    version: self.car_version,
                })
                .await?;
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
                self.car_channel = Some(info.channel.to_owned());
                self.handshake(HandshakeEvent::Statistics { online: self.up })
                    .await?;
                self.dispatch(SessionEvent::ChannelId(self.car_channel.clone()))
                    .await?;
                self.configure_video_queue();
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
                self.behavior.feature_configs(&configs);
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
                let asked = gps.is_none_or(|info| matches!(info.flag, 1 | 2));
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
            HU_AUTHEN_REQUEST => self.answer(&message.body).await?,
            HU_AUTHEN_RESULT => {
                let Some(passed) = proto::decode_authen_result(&message.body) else {
                    tracing::warn!("carlife.auth.invalid_result reason=missing_or_invalid_field");
                    return Ok(());
                };
                self.status.with(|s| s.carlife.accepted = Some(passed));
                tracing::info!(passed, "carlife.auth.head_unit_verdict");
            }
            HU_VIDEO_ENCODER_INIT => {
                // Repeated INIT asks for the negotiated format again.
                if let Some(current) = self.init_format {
                    return self
                        .send(VIDEO_ENCODER_INIT_DONE, &proto::video_encoder_info(current))
                        .await;
                }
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
                self.init_format = Some(in_force);
                self.current_fps = in_force.frame_rate;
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
                self.send(FOREGROUND, &[]).await?;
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
                self.start_video().await?;
            }
            HU_VIDEO_ENCODER_PAUSE | HU_VIDEO_ENCODER_RESET => {
                tracing::info!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(message.service_type)
                );
                if let Some(touch) = self.touch.cancel() {
                    self.send_panel_input(PanelInput::Touch(touch)).await;
                }
                self.reset_video_timeline();
                let reset = message.service_type == HU_VIDEO_ENCODER_RESET;
                self.awaiting_idr = reset
                    && matches!(self.encoder, Encoder::Playing(_))
                    && self.init_format.is_some()
                    && self.car_version.is_some_and(|(major, _)| major >= 2);
                if !self.awaiting_idr {
                    // A PAUSE before the initial START cannot authorize a resume.
                    self.encoder = if !reset
                        && self.init_format.is_some()
                        && !matches!(self.encoder, Encoder::Stopped)
                    {
                        Encoder::Paused(Instant::now())
                    } else {
                        Encoder::Stopped
                    };
                    self.status.with(|s| s.carlife.encoding = false);
                    self.ports.outlet.encoding(false);
                    self.notify_state_changed();
                }
                let state = if reset {
                    VideoEncoderState::Reset
                } else {
                    VideoEncoderState::Paused
                };
                self.dispatch(SessionEvent::VideoEncoder(state)).await?;
                if self.awaiting_idr {
                    self.request_keyframe(KeyframeReason::EncoderReset).await?;
                }
            }
            HU_VIDEO_ENCODER_FRAME_RATE_CHANGE => {
                let asked = proto::decode_frame_rate(&message.body).unwrap_or(0);
                // Only a car that nothing else has a rate for changes its own: the
                // file's rate and a preset's are what the phone renders at, and
                // another would leave the car pacing a picture it never sends.
                let fixed =
                    self.settings.screen.fps.is_some() || self.channel_entry.preset.is_some();
                let accepted = match asked {
                    MIN_FPS..=MAX_FPS if !fixed => asked,
                    _ => self.current_fps,
                };
                tracing::info!(
                    "carlife.msg.recv service_type={} frameRate={asked} served_frameRate={accepted}",
                    names::ServiceType(HU_VIDEO_ENCODER_FRAME_RATE_CHANGE)
                );
                self.current_fps = accepted;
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
            HU_GO_TO_FOREGROUND | HU_VEHICLE_FOREGROUND => {
                tracing::debug!(
                    "carlife.msg.recv service_type={}",
                    names::ServiceType(message.service_type)
                );
                if message.service_type == HU_GO_TO_FOREGROUND {
                    self.send(GO_TO_FOREGROUND_RESPONSE, &[]).await?;
                }
                if self.init_format.is_some() && self.behavior.recover_video_on_foreground() {
                    match self.encoder {
                        Encoder::Stopped => {}
                        Encoder::Paused(_) => self.start_video().await?,
                        Encoder::Playing(_) => {
                            self.request_keyframe(KeyframeReason::EncoderStart).await?
                        }
                    }
                }
            }
            HU_DATA_SUBSCRIBE | HU_DATA_SUBSCRIBE_START | HU_DATA_SUBSCRIBE_STOP => {
                self.subscription(message.service_type, &message.body)
                    .await?;
            }
            HU_MODULE_CONTROL => {
                let Some(control) = proto::ModuleControl::decode(&message.body) else {
                    tracing::warn!("malformed module control");
                    return Ok(());
                };
                self.ports.delegate.event(Event::ModuleControl(control));
                let standard = command_for_control(control);
                let music_idle = control.module == proto::MUSIC_MODULE
                    && standard.is_some()
                    && !self.behavior.carlife_music();
                let command = standard
                    .or_else(|| self.behavior.module_command(control))
                    .filter(|&cmd| {
                        !music_idle
                            && self
                                .behavior
                                .accept_module_command(Instant::now().into_std(), cmd)
                    });
                tracing::info!(
                    "carlife.msg.recv service_type={} moduleID={}({}) statusID={}({}) action={}",
                    names::ServiceType(HU_MODULE_CONTROL),
                    control.module,
                    names::module(control.module),
                    control.state,
                    names::module_state(control.module, control.state),
                    action_name(command),
                );
                if music_idle {
                    return self.report_music(proto::MUSIC_IDLE).await;
                }
                if let Some(command) = command {
                    self.send_panel_input(PanelInput::Command(command)).await;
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
        let Some(event) = InputEvent::decode(message.service_type, &message.body) else {
            self.unknown(
                &chunk,
                Some(message.service_type),
                "invalid_or_unknown_input",
            );
            return;
        };
        let input = if self
            .behavior
            .accept_input(Instant::now().into_std(), &event)
        {
            self.panel_input(&event)
        } else {
            None
        };
        self.ports.delegate.event(Event::Input(event));
        if let Some(input) = input {
            self.send_panel_input(input).await;
        }
    }

    fn panel_input(&mut self, event: &InputEvent) -> Option<PanelInput> {
        if let InputEvent::Key(key) = event {
            let command = command_for(*key);
            tracing::info!(
                "carlife.msg.recv service_type={} keycode={:#04x}({}) action={}",
                names::ServiceType(TOUCH_HARD_KEY),
                key,
                names::keycode(*key),
                action_name(command)
            );
            return event
                .voice_key()
                .map(PanelInput::VoiceKey)
                .or_else(|| command.map(PanelInput::Command));
        }
        match self.touch.map(event, self.canvas()) {
            Ok(touch) => touch.map(PanelInput::Touch),
            Err(error) => {
                tracing::warn!(?error, ?event, "carlife.touch_rejected");
                None
            }
        }
    }

    async fn send_panel_input(&mut self, input: PanelInput) {
        if let Err(error) = self.ports.input.panel_input(input).await {
            tracing::warn!(?error, ?input, "carlife.input_send_failed");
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
        if self.recording != Some(self.mic_owner()) {
            // The previous recorder may still be sending while its MIC_END
            // is blocked. Never deliver those samples to the new call.
            tracing::trace!("carlife.mic_dropped reason=not_recording");
            return;
        }
        self.ports.voice.mic(&message.body);
    }

    /// A fixed profile size takes precedence over settings, the channel table
    /// and the car. Frame rate is negotiated independently.
    fn screen_in_place_of(
        &self,
        named: proto::VideoEncoderInfo,
    ) -> (proto::VideoEncoderInfo, &'static str, &'static str) {
        let table = self.channel_entry.preset;
        let resolution = self
            .behavior
            .fixed_video_size()
            .map(|r| (r.width as i32, r.height as i32, "profile"))
            .or_else(|| {
                self.settings
                    .screen
                    .size
                    .map(|r| (r.width as i32, r.height as i32, "config"))
            })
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
        self.init_format
            .map_or((u32::from(u16::MAX), u32::from(u16::MAX)), |screen| {
                (screen.width.max(1) as u32, screen.height.max(1) as u32)
            })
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

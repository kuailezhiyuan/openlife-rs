//! Session event loop and lane scheduling.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{future::Either, stream, StreamExt};
use openlife_proto::auth;
use openlife_proto::media::Media;
use openlife_proto::now_playing::Track;
use openlife_proto::service::*;
use openlife_proto::transport::{Receiver, Sender, Transport};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::behavior::{HostCommand, KeyframeReason, SessionEvent, SessionHandle};
use super::call::Calls;
use super::panel::TouchParser;
use super::subscriptions;
use super::voice as audio;
use super::writes::{Pending, Writes};
use super::{Encoder, Feeds, Prompt, Session, FALLBACK, HEARTBEAT, PROBE_QUIET, PROGRESS_PERIOD};
use crate::link::{Ports, SessionState};
use crate::machine::{ChannelEntry, Machine};
use crate::outlet::{Frame, Video};
use crate::proto;

pub(super) async fn serve(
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
        calls: Calls::default(),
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

//! Session event loop and lane scheduling.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{future::Either, stream, Stream, StreamExt};
use openlife_proto::auth;
use openlife_proto::media::Media;
use openlife_proto::now_playing::Track;
use openlife_proto::service::*;
use openlife_proto::transport::{Receiver, Sender, Transport};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::audio::Audio;
use super::behavior::{HostCommand, KeyframeReason, SessionEvent, SessionHandle};
use super::native::{Native, WRITE_LIMIT};
use super::panel::TouchParser;
use super::subscriptions;
use super::writes::{Pending, Writes};
use super::{Encoder, Feeds, Prompt, Session, FALLBACK, HEARTBEAT, PROBE_QUIET, PROGRESS_PERIOD};
use crate::link::{Ports, SessionState};
use crate::machine::{ChannelEntry, Machine};
use crate::outlet::{Frame, Video};
use crate::proto;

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
        media: video.as_ref().and_then(|_| outlet.take_media()),
        navi: Arc::new(std::sync::Mutex::new(super::NaviLane {
            rx: video.as_ref().and_then(|_| outlet.take_navi()),
            ..Default::default()
        })),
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
    let (acquire, mut requests) = mpsc::channel(1);
    let (handle, host_rx) = SessionHandle::channel(feeds.navi.clone(), acquire);
    let owner = handle.owner.clone();
    let mut session = Session {
        feeds: Some(feeds),
        host_rx,
        native: None,
        writes: Writes::default(),
        audio: Audio::default(),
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
        music_running: false,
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
    let mut audio_sleep = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let mut audio_armed: Option<Instant> = None;
    let mut video_sleep = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
    let mut video_armed: Option<Instant> = None;

    let mut sched = LoopSchedule::new();

    loop {
        session.advance_audio().await?;
        let pending_deadline = session.writes.deadline();
        let audio_due = session.audio_deadline();
        let modules_due = session.modules_due.as_ref().map(|(at, _)| *at);
        let plugin_deadline = session.behavior.next_deadline().map(Instant::from_std);
        sync_timer(modules_sleep.as_mut(), &mut modules_armed, modules_due);
        sync_timer(plugin_sleep.as_mut(), &mut plugin_armed, plugin_deadline);
        sync_lazy_timer(audio_sleep.as_mut(), &mut audio_armed, audio_due);
        sync_lazy_timer(
            video_sleep.as_mut(),
            &mut video_armed,
            session.video_deadline(),
        );

        let guards = sched.step(&session, plugin_deadline, modules_due);
        let feeds = session.feeds.as_mut().expect("live session owns its feeds");
        tokio::select! {
            biased;
            Some(request) = requests.recv() => {
                let deadline = Instant::now() + WRITE_LIMIT;
                if let Some(grant) = tokio::time::timeout_at(deadline, session.prepare_native(request, &owner)).await?? {
                    let exited = run_native(
                        &mut session,
                        incoming.as_mut(),
                        &mut keyframes,
                        video_sleep.as_mut(),
                        &mut video_armed,
                        plugin_sleep.as_mut(),
                        &mut plugin_armed,
                        &mut sched,
                        grant,
                        deadline,
                    ).await?;
                    if exited {
                        return Ok(());
                    }
                }
            }
            _ = tokio::time::sleep_until(pending_deadline.unwrap_or_else(Instant::now)), if pending_deadline.is_some() => {
                anyhow::bail!("session write timed out");
            }
            changed = session.streaming.changed() => {
                changed.context("screen stream publisher disconnected")?;
                session.observe_stream().await?;
            }
            done = next_control_write(
                &mut session.writes.greeting,
                &mut session.writes.audio,
                &mut session.writes.module,
            ) => {
                session.on_write_done(done).await?;
            }
            _ = &mut modules_sleep, if modules_armed.is_some() => {
                modules_armed = None;
                sched.incoming_run = 0;
                session.behavior.lock_profile();
                session.configure_video_queue();
                session.initial_modules().await?;
                session.dispatch(SessionEvent::Ready).await?;
            }
            // An expired segment must close before a simultaneous ReplyAt
            // can select the next sample rate.
            _ = &mut audio_sleep, if audio_armed.is_some() => {
                audio_armed = None;
                session.audio_timeout();
            }
            input = next_pair(
                recv_incoming(incoming.as_mut(), guards.allow_incoming),
                recv_feed(guards.allow_host.then_some(&mut session.host_rx)),
                sched.prefer_incoming,
            ) => match input {
                Either::Left(Some(Ok(chunk))) => {
                    sched.on_incoming(guards.due);
                    car_io(pending_deadline, session.handle(chunk)).await?;
                }
                Either::Left(Some(Err(e))) => return Err(e.into()),
                Either::Left(None) => return Ok(()),
                Either::Right(command) => {
                    sched.on_host(guards.due);
                    sched.host_open = command.is_some();
                    session.host_command(command).await?;
                }
            },
            _ = &mut plugin_sleep, if plugin_armed.is_some() && !guards.defer_tick => {
                // A command may have arrived while the timer slept and
                // the blocked FIFO was not being polled.
                if !sched.should_defer_tick(&session.host_rx, guards.blocked_host) {
                    plugin_armed = None;
                    sched.on_tick();
                    let video_queue_empty = feeds.video.as_ref().is_none_or(|v| v.snapshot().queued_frames == 0);
                    if session.streaming.has_changed()? {
                        session.observe_stream().await?;
                    }
                    session.dispatch(SessionEvent::Tick { video_queue_empty }).await?;
                }
            }
            // Confirm bulk writes after input so EOF and control lanes stay responsive.
            done = next_bulk_write(&mut session.writes.media, &mut session.writes.idr) => {
                session.on_write_done(done).await?;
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
            said = recv_feed(feeds.playing.as_mut()), if session.writes.media.is_none() => match said {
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
                car_io(pending_deadline, session.send(GO_TO_DESKTOP, &[])).await?;
            },
            // Only a tick moves the schedule forward, so a busy stream of
            // messages cannot starve the video channel.
            _ = &mut video_sleep, if video_armed.is_some() => {
                video_armed = None;
                let now = Instant::now();
                if let Some(target) = session.video_deadline() {
                    if target <= now {
                        car_io(pending_deadline, session.tick()).await?;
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
            // P2L gives speech priority over bulk traffic.
            Some(item) = super::NaviLane::recv(&feeds.navi), if guards.allow_navi => session.send_navi(item),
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
                                !session.host_rx.is_closed()
                                    || !session.host_rx.is_empty()
                            }
                            _ => true,
                        };
                        session.send_media(item, confirm).await?;
                    }
                }
                Either::Left(None) => feeds.media = None,
                Either::Right((generation, frame)) => {
                    session.submit_video(&mut sched, pending_deadline, generation, frame).await?;
                }
            },
            // Nothing else was ready. Resume reading the HU immediately.
            _ = std::future::ready(()), if guards.yield_input => {}
        }
    }
}

/// Drain pending managed writes, grant exclusive native ownership, and run
/// the native I/O phase until release finishes. Returns `true` on clean HU EOF.
#[allow(clippy::too_many_arguments)]
async fn run_native<W: Sender, S: Stream<Item = std::io::Result<openlife_proto::Chunk>>>(
    session: &mut Session<'_, W>,
    mut incoming: std::pin::Pin<&mut S>,
    keyframes: &mut Option<watch::Receiver<u64>>,
    mut video_sleep: std::pin::Pin<&mut tokio::time::Sleep>,
    video_armed: &mut Option<Instant>,
    mut plugin_sleep: std::pin::Pin<&mut tokio::time::Sleep>,
    plugin_armed: &mut Option<Instant>,
    sched: &mut LoopSchedule,
    grant: super::native::Grant,
    mut write_deadline: Instant,
) -> Result<bool> {
    let mut preparing = Some(grant);
    let mut writing = None;
    loop {
        if preparing.is_some() {
            tokio::time::timeout_at(write_deadline, session.advance_audio())
                .await
                .context("drain audio for native session")??;
            if session.audio_ready()
                && session.writes.module.is_none()
                && session.writes.media.is_none()
            {
                session.grant_native(preparing.take().unwrap());
            }
        }
        if writing.is_none() && session.native.as_ref().is_some_and(Native::closing) {
            write_deadline = Instant::now() + WRITE_LIMIT;
            writing = tokio::time::timeout_at(write_deadline, session.clean_native()).await??;
        }
        if preparing.is_none() && session.native.is_none() {
            return Ok(false);
        }
        let pending_deadline = Some(write_deadline)
            .into_iter()
            .chain(session.writes.deadline())
            .min()
            .expect("native phase always tracks a write deadline");
        let plugin_deadline = session.behavior.next_deadline().map(Instant::from_std);
        sync_timer(plugin_sleep.as_mut(), plugin_armed, plugin_deadline);
        sync_lazy_timer(
            video_sleep.as_mut(),
            video_armed,
            session.video_deadline(),
        );

        let due = plugin_deadline.is_some_and(|at| at <= Instant::now());
        if !due {
            sched.incoming_due = 0;
        }
        let yield_input = sched.incoming_run == INPUT_QUOTA && !due;
        if sched.incoming_run == INPUT_QUOTA {
            sched.incoming_run = 0;
        }
        let allow_incoming = !yield_input && sched.incoming_due < INPUT_QUOTA;
        let allow_video = session.writes.idr.is_none();
        let allow_native = preparing.is_none() && writing.is_none();
        let home = session.ports.home.clone();
        let video = session
            .feeds
            .as_ref()
            .expect("live session owns its feeds")
            .video
            .clone();

        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(pending_deadline) => {
                anyhow::bail!("native session write timed out");
            }
            written = Pending::finish(&mut writing) => {
                session.native.as_mut().unwrap().written(written?);
            }
            changed = session.streaming.changed() => {
                changed.context("screen stream publisher disconnected")?;
                session.observe_stream().await?;
            }
            done = next_control_write(
                &mut session.writes.greeting,
                &mut session.writes.audio,
                &mut session.writes.module,
            ) => {
                session.on_write_done(done).await?;
            }
            chunk = recv_incoming(incoming.as_mut(), allow_incoming) => match chunk {
                Some(Ok(chunk)) => {
                    sched.on_incoming(due);
                    car_io(Some(pending_deadline), session.handle(chunk)).await?;
                }
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(true),
            },
            _ = &mut plugin_sleep, if plugin_armed.is_some() => {
                *plugin_armed = None;
                sched.on_tick();
                let video_queue_empty = video.as_ref().is_none_or(|v| v.snapshot().queued_frames == 0);
                if session.streaming.has_changed()? {
                    session.observe_stream().await?;
                }
                session.dispatch(SessionEvent::Tick { video_queue_empty }).await?;
            }
            done = next_bulk_write(&mut session.writes.media, &mut session.writes.idr) => {
                session.on_write_done(done).await?;
            }
            _ = keyframe_requested(keyframes) => {
                if video.as_ref().expect("video queue owns requests").take_keyframe_demand() {
                    session.request_keyframe(KeyframeReason::QueueDrop).await?;
                }
            }
            _ = home.notified() => {
                car_io(Some(pending_deadline), session.send(GO_TO_DESKTOP, &[])).await?;
            }
            _ = &mut video_sleep, if video_armed.is_some() => {
                *video_armed = None;
                let now = Instant::now();
                if let Some(target) = session.video_deadline() {
                    if target <= now {
                        car_io(Some(pending_deadline), session.tick()).await?;
                        session.next_tick = Instant::now() + HEARTBEAT;
                    } else {
                        *video_armed = Some(target);
                        video_sleep.as_mut().reset(target);
                    }
                }
            }
            next = next_pair(
                async {
                    if allow_native {
                        Native::next(&mut session.native).await
                    } else {
                        std::future::pending().await
                    }
                },
                recv_video(video.as_ref().filter(|_| allow_video)),
                sched.prefer_music,
            ) => match next {
                Either::Left(write) => {
                    sched.prefer_music = false;
                    if let Some(write) = write {
                        if !session.native.as_ref().unwrap().closing() {
                            write_deadline = Instant::now() + WRITE_LIMIT;
                            writing = tokio::time::timeout_at(write_deadline, session.native_write(write)).await??;
                        }
                    }
                }
                Either::Right((generation, frame)) => {
                    session.submit_video(sched, Some(pending_deadline), generation, frame).await?;
                }
            },
            _ = std::future::ready(()), if yield_input => {}
        }
    }
}

impl<W: Sender> Session<'_, W> {
    async fn submit_video(
        &mut self,
        sched: &mut LoopSchedule,
        pending_deadline: Option<Instant>,
        generation: usize,
        frame: Frame,
    ) -> Result<()> {
        if self.streaming.has_changed()? {
            self.observe_stream().await?;
        }
        if self.ports.outlet.video_generation() == generation {
            sched.prefer_music = true;
            match car_io(pending_deadline, self.send_video(frame)).await? {
                Some(openlife_proto::transport::WriteStart::Done) => {
                    self.confirm_idr(generation).await?;
                }
                Some(openlife_proto::transport::WriteStart::Pending(write)) => {
                    self.writes.idr = Some(Pending::idr(write, generation));
                }
                None => {}
            }
        }
        Ok(())
    }

    async fn on_write_done(&mut self, done: WriteDone) -> Result<()> {
        match done {
            WriteDone::Greeting(steps) => self.run_handshake(steps?).await,
            WriteDone::Audio(after) => self.finish_audio_write(after?).await,
            WriteDone::Module(result) => {
                result?;
                self.flush_actions().await
            }
            WriteDone::Media(result) => result,
            WriteDone::Idr(generation) => self.confirm_idr(generation?).await,
        }
    }

    async fn confirm_idr(&mut self, generation: usize) -> Result<()> {
        let covers_loss = self
            .feeds
            .as_ref()
            .expect("live session owns its feeds")
            .video
            .as_ref()
            .expect("IDR requires a video queue")
            .confirm_idr(generation);
        if let Some(covers_loss) = covers_loss {
            self.awaiting_idr = false;
            if covers_loss {
                self.dispatch(SessionEvent::VideoIdrSent).await?;
            }
        }
        Ok(())
    }
}

enum WriteDone {
    Greeting(Result<std::vec::IntoIter<super::handshake::HandshakeStep>>),
    Audio(Result<super::audio::AfterAudio>),
    Module(Result<()>),
    Media(Result<()>),
    Idr(Result<usize>),
}

async fn next_control_write(
    greeting: &mut Option<Pending<std::vec::IntoIter<super::handshake::HandshakeStep>>>,
    audio: &mut Option<Pending<super::audio::AfterAudio>>,
    module: &mut Option<Pending<()>>,
) -> WriteDone {
    tokio::select! {
        biased;
        steps = Pending::finish(greeting) => WriteDone::Greeting(steps),
        after = Pending::finish(audio) => WriteDone::Audio(after),
        done = Pending::finish(module) => WriteDone::Module(done),
    }
}

async fn next_bulk_write(
    media: &mut Option<Pending<()>>,
    idr: &mut Option<Pending<usize>>,
) -> WriteDone {
    tokio::select! {
        biased;
        done = Pending::finish(media) => WriteDone::Media(done),
        generation = Pending::finish(idr) => WriteDone::Idr(generation),
    }
}

// A serial writer can block inside a select branch, including on heartbeats.
// Share an outstanding write's deadline, or start a fresh one on submission.
// A timeout may leave a partial frame on the wire, so retire the connection.
async fn car_io<T>(
    pending: Option<Instant>,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let deadline = pending.unwrap_or_else(|| Instant::now() + WRITE_LIMIT);
    tokio::time::timeout_at(deadline, operation)
        .await
        .context("car I/O timed out")?
}

const INPUT_QUOTA: usize = 8;

struct LoopSchedule {
    incoming_run: usize,
    incoming_due: usize,
    host_due: usize,
    host_open: bool,
    prefer_incoming: bool,
    prefer_music: bool,
}

struct StepGuards {
    due: bool,
    blocked_host: bool,
    defer_tick: bool,
    yield_input: bool,
    allow_incoming: bool,
    allow_host: bool,
    allow_video: bool,
    allow_music: bool,
    allow_navi: bool,
}

impl LoopSchedule {
    fn new() -> Self {
        Self {
            incoming_run: 0,
            incoming_due: 0,
            host_due: 0,
            host_open: true,
            prefer_incoming: true,
            prefer_music: true,
        }
    }

    fn should_defer_tick(&self, host_rx: &mpsc::Receiver<HostCommand>, blocked_host: bool) -> bool {
        blocked_host && !host_rx.is_empty()
    }

    fn step<W: Sender>(
        &mut self,
        session: &Session<'_, W>,
        plugin_deadline: Option<Instant>,
        modules_due: Option<Instant>,
    ) -> StepGuards {
        let poll_host = self.host_open
            && session.up
            && modules_due.is_none()
            && session.audio_ready()
            && session.writes.greeting.is_none()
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
        let blocked_host = !poll_host
            && !matches!(session.prompt, Prompt::Waiting)
            && session.up
            && modules_due.is_none()
            && self.host_due < INPUT_QUOTA;
        let defer_tick = self.should_defer_tick(&session.host_rx, blocked_host);
        let host_waiting = !session.host_rx.is_empty();
        // Continuous HU input must yield to outgoing feeds. A queued host
        // command or due Tick has its own STOP budget above and stays first.
        let yield_input = self.incoming_run == INPUT_QUOTA
            && !(poll_host && host_waiting)
            && (!due || defer_tick);
        if self.incoming_run == INPUT_QUOTA {
            self.incoming_run = 0;
        }
        StepGuards {
            due,
            blocked_host,
            defer_tick,
            yield_input,
            allow_incoming: !yield_input && (defer_tick || self.incoming_due < INPUT_QUOTA),
            allow_host: poll_host && self.host_due < INPUT_QUOTA,
            allow_video: session.writes.idr.is_none(),
            allow_music: !session.audio.in_call() && session.writes.media.is_none(),
            allow_navi: session.navigation_ready(),
        }
    }

    fn on_incoming(&mut self, due: bool) {
        self.incoming_run += 1;
        if self.incoming_run == INPUT_QUOTA {
            self.prefer_incoming = false;
        }
        self.incoming_due += usize::from(due);
    }

    fn on_host(&mut self, due: bool) {
        self.prefer_incoming = true;
        self.incoming_run = 0;
        self.host_due += usize::from(due);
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

async fn recv_incoming<S: Stream>(
    mut incoming: std::pin::Pin<&mut S>,
    allowed: bool,
) -> Option<S::Item> {
    if allowed {
        incoming.next().await
    } else {
        std::future::pending().await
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

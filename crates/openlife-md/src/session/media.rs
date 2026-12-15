//! Media, navigation prompt, voice, and video stream delivery for a session.

use super::{
    audio, outgoing, Context, Encoder, Frame, KeyframeReason, Media, Navi, NowPlaying, Pending,
    Prompt, Result, Sender, Session, SessionEvent, Track, VideoEncoderState, Voice,
    WriteCompletion, HEARTBEAT, MEDIA_DATA, MEDIA_INFO, MEDIA_INIT, MEDIA_PAUSE,
    MEDIA_PROGRESS_BAR, MEDIA_RESUME_PLAY, MEDIA_STOP, MODULE_STATUS, NAVI_TTS_DATA, NAVI_TTS_END,
    NAVI_TTS_INIT, PROBE_WAIT, TTS_IDLE, VIDEO_DATA, VIDEO_HEARTBEAT, VR_DATA,
};
use openlife_proto::{frame, names, proto};
use std::time::Duration;
use tokio::time::Instant;

/// Where in the song it is playing, and whether it is still moving through it.
///
/// The phone says a position when it says anything at all about playback, and
/// nothing between those moments; the car's bar is drawn from a position at a
/// moment of its own, so the two are kept together here.
#[derive(Clone, Copy)]
pub(super) struct Playhead {
    /// Milliseconds into the song when the phone said so.
    pub(super) elapsed: Duration,
    /// The moment that reading belongs to.
    pub(super) at: Instant,
    /// Whether the song was playing then.
    pub(super) moving: bool,
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn start_video(&mut self) -> Result<()> {
        let now = Instant::now();
        // Pictures produced during PAUSE never reached the decoder.
        if matches!(self.encoder, Encoder::Paused(_)) && self.behavior.recover_video_on_foreground()
        {
            self.awaiting_idr = true;
        }
        self.reset_video_timeline();
        self.encoder = Encoder::Playing(now);
        self.status.with(|s| s.carlife.encoding = true);
        self.ports.outlet.encoding(true);
        self.notify_state_changed();
        self.dispatch(SessionEvent::VideoEncoder(VideoEncoderState::Started))
            .await?;
        self.channel_touched = Some(now);
        self.next_tick = now;
        self.request_keyframe(KeyframeReason::EncoderStart).await
    }

    pub(super) fn video_deadline(&self) -> Option<Instant> {
        match self.encoder {
            Encoder::Playing(_) => Some(self.next_tick),
            Encoder::Paused(last) if self.car_version.is_some_and(|(major, _)| major >= 2) => self
                .behavior
                .video_pause_keepalive()
                .map(|interval| last + interval),
            _ => None,
        }
    }

    pub(super) async fn tick(&mut self) -> Result<()> {
        if let Encoder::Paused(last) = &mut self.encoder {
            *last = Instant::now();
            let timestamp = self.session_start.elapsed().as_millis() as u32;
            return self.send_frame(VIDEO_DATA, timestamp, &[]).await;
        }
        let idle = self
            .channel_touched
            .is_none_or(|touched| touched.elapsed() >= HEARTBEAT);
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
    pub(super) async fn probe(&mut self) -> Result<()> {
        tokio::time::timeout(PROBE_WAIT, self.send(VIDEO_HEARTBEAT, &[]))
            .await
            .context("CarLife idle probe timed out")??;
        tracing::info!("carlife.probe result=sent");
        Ok(())
    }

    pub(super) fn video_frame_limit(&self) -> usize {
        let protocol_limit = frame::max_body(frame::VIDEO) as usize;
        self.behavior
            .max_video_frame_bytes()
            .map_or(protocol_limit, |limit| limit.min(protocol_limit))
    }

    pub(super) fn configure_video_queue(&self) {
        if let Some(video) = &self.feeds.as_ref().expect("live session").video {
            video.set_limits(self.behavior.video_queue_limits(), self.video_frame_limit());
        }
    }

    pub(super) fn reset_video_timeline(&mut self) {
        // Advancing the queue generation also retires unconfirmed writes.
        if let Some(video) = &self.feeds.as_ref().expect("live session").video {
            video.discard_pending();
        }
    }

    /// One picture from the CarPlay side, on the video channel.
    ///
    /// A frame that arrives before the car has started the encoder, or while it
    /// has it paused, is dropped rather than queued: the car is not expecting
    /// pictures then, and one held back would arrive attached to a timestamp
    /// measured from a start that has since been reset.
    pub(super) async fn send_video(&mut self, frame: Frame) -> Result<Option<WriteCompletion>> {
        let Encoder::Playing(started_at) = self.encoder else {
            return Ok(None);
        };
        // Includes pictures queued before the head unit identified itself.
        let cap = self.video_frame_limit();
        if frame.data.len() > cap {
            tracing::warn!(
                bytes = frame.data.len(),
                cap,
                "carlife.video.frame_too_large"
            );
            self.awaiting_idr = true;
            self.request_keyframe(KeyframeReason::FrameTooLarge).await?;
            return Ok(None);
        }
        if self.awaiting_idr && !frame.keyframe && !frame.data.is_empty() {
            return Ok(None);
        }
        let timestamp_ms = started_at.elapsed().as_millis() as u32;
        let chunk = frame::Chunk {
            channel: frame::VIDEO,
            body: frame::encode(frame::VIDEO, VIDEO_DATA, timestamp_ms, &frame.data),
        };
        let write = if frame.keyframe && !frame.data.is_empty() {
            self.writer.start_confirmed(chunk).await.map(Some)
        } else {
            self.writer.send(chunk).await.map(|()| None)
        };
        match write {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tracing::warn!(%error, "carlife.video.queue_full");
                if self.behavior.video_queue_limits().is_some() && !frame.data.is_empty() {
                    self.awaiting_idr = true;
                }
                self.request_keyframe(KeyframeReason::TransportBackpressure)
                    .await?;
                Ok(None)
            }
            result => {
                let completion = result.context("send video frame")?;
                self.channel_touched = Some(Instant::now());
                Ok(completion)
            }
        }
    }

    pub(super) async fn observe_stream(&mut self) -> Result<()> {
        let open = *self.streaming.borrow_and_update();
        self.dispatch(SessionEvent::VideoStream(open)).await
    }

    pub(super) async fn request_keyframe(&mut self, reason: KeyframeReason) -> Result<()> {
        if !matches!(self.encoder, Encoder::Playing(_))
            || self.feeds.as_ref().expect("live session").video.is_none()
        {
            return Ok(());
        }
        // START and a stream change can be ready in the same select round.
        if self.streaming.has_changed()? {
            self.observe_stream().await?;
        }
        self.dispatch(SessionEvent::VideoKeyframeDemand(reason))
            .await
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
    pub(super) async fn send_media(&mut self, item: Media, confirm: bool) -> Result<()> {
        if !self.behavior.carlife_music() {
            // A late Bluetooth selection mutes future music. The player already
            // opened on the wire still needs STOP before a call takes over.
            self.media_streaming |= self.media_format.take().is_some();
            return Ok(());
        }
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
                // Keep waiting PCM in the timed queue, not behind a stalled
                // TCP write. USB already completes a whole packet inline.
                if !confirm {
                    return self.send_frame(MEDIA_DATA, timestamp_ms, &data).await;
                }
                if let Some(chunk) = outgoing(MEDIA_DATA, timestamp_ms, &data) {
                    let write = self
                        .writer
                        .start_confirmed(chunk)
                        .await
                        .context("send music PCM")?;
                    self.writes.media = Some(Pending::media(write));
                }
                Ok(())
            }
            // The phone stopped playing. Saying so is what lets the car put down
            // what it took up for the stream rather than hold it over silence.
            Media::Ended => {
                self.media_format = None;
                self.media_streaming = false;
                if !confirm {
                    return self.send(MEDIA_STOP, &[]).await;
                }
                // A following call may start on another socket. Keep the local
                // STOP completion so its first VR report cannot overtake it.
                self.writes.media = Some(self.start_write(MEDIA_STOP, 0, &[], ()).await?);
                Ok(())
            }
        }
    }

    pub(super) async fn send_navi(&mut self, item: Navi) -> Result<()> {
        match item {
            Navi::Format { rate, channels } => {
                if self.navi_format != Some((rate, channels)) {
                    self.close_navi().await?;
                    self.navi_format = Some((rate, channels));
                }
                Ok(())
            }
            Navi::Pcm { timestamp_ms, data } if matches!(self.prompt, Prompt::Closed) => {
                self.prompt = Prompt::Buffered { timestamp_ms, data };
                self.notify_state_changed();
                self.dispatch(SessionEvent::TtsStarting).await
            }
            Navi::Pcm { timestamp_ms, data } => self.prompt_pcm(timestamp_ms, &data).await,
            Navi::Ended => self.close_navi().await,
        }
    }

    pub(super) async fn emit_tts_init(&mut self) -> Result<()> {
        if matches!(self.prompt, Prompt::CallPending) {
            self.prompt = Prompt::Call;
            return self
                .call_write(NAVI_TTS_INIT, 0, &proto::media_init(16_000, 1))
                .await;
        }
        let Prompt::Buffered { timestamp_ms, data } = &mut self.prompt else {
            tracing::warn!("EmitTtsInit without a buffered prompt");
            return Ok(());
        };
        let (timestamp_ms, data) = (*timestamp_ms, std::mem::take(data));
        let (rate, channels) = self.navi_format.unwrap_or((16_000, 1));
        self.send(NAVI_TTS_INIT, &proto::media_init(rate, channels))
            .await?;
        self.prompt_pcm(timestamp_ms, &data).await
    }

    async fn prompt_pcm(&mut self, timestamp_ms: u32, data: &[u8]) -> Result<()> {
        self.send_frame(NAVI_TTS_DATA, timestamp_ms, data).await?;
        self.prompt = Prompt::Playing {
            deadline: Instant::now() + TTS_IDLE,
        };
        Ok(())
    }

    pub(super) async fn close_navi(&mut self) -> Result<()> {
        if matches!(self.prompt, Prompt::Playing { .. } | Prompt::Call) {
            self.writes.tts_end = Some(self.start_write(NAVI_TTS_END, 0, &[], ()).await?);
            self.prompt = Prompt::Closed;
        }
        Ok(())
    }

    // A call and an assistant share the same confirmed microphone and VR writes.
    pub(super) async fn start_audio(&mut self, mut writes: Vec<audio::AudioCommand>) -> Result<()> {
        use audio::{AudioCommand::*, VrStatus};
        if self.voice_open {
            self.voice_open = false;
            writes.splice(..0, [VrStop, MicEnd, SetVrModule(VrStatus::Idle)]);
        }
        let mut commands = writes.into_iter();
        let Some(first) = commands.next() else {
            return Ok(());
        };
        self.writes.audio_tail = commands;
        self.audio_command(first).await
    }

    pub(super) async fn send_voice(&mut self, item: Voice) -> Result<()> {
        use audio::{AudioCommand::*, VrStatus};
        match item {
            Voice::Format { rate, channels } => {
                if self.voice_open && self.voice_format == Some((rate, channels)) {
                    return Ok(());
                }
                self.voice_format = Some((rate, channels));
            }
            Voice::Pcm { timestamp_ms, data } if self.voice_open => {
                return self.send_frame(VR_DATA, timestamp_ms, &data).await;
            }
            Voice::Ended => return self.start_audio(Vec::new()).await,
            Voice::Pcm { .. } => {}
        }
        let (rate, channels) = self.voice_format.unwrap_or((16_000, 1));
        let mut writes = vec![
            MicStart,
            SetVrModule(VrStatus::Running),
            VrInit { rate, channels },
        ];
        if let Voice::Pcm { timestamp_ms, data } = item {
            let pcm = VrData { timestamp_ms, data };
            if pcm.validate() {
                writes.push(pcm);
            }
        }
        self.start_audio(writes).await?;
        self.voice_open = true;
        Ok(())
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
    pub(super) async fn send_playing(&mut self, item: NowPlaying) -> Result<()> {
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
                if started && self.art.take().is_some() {
                    self.art_dirty = true;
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
                // A change of play state is the media channel's news: the car's
                // own pause, and a resume only after a pause — a song that
                // started with the channel is not one being resumed, and was
                // told as the stream opened. The phone repeats the state with
                // every reading, so only a change of it is worth a message.
                if let Some(playing) = position.playing {
                    if playing == was_moving {
                        return Ok(());
                    }
                    let music = !self.calls.owns_audio() && self.behavior.carlife_music();
                    if music && playing && had_reading {
                        self.send(MEDIA_RESUME_PLAY, &[]).await?;
                        // And then a start again, everything a start gets: a
                        // player the car put down for the pause is one it is
                        // given back the way it was given it. A resume with no
                        // stream open has no format to announce, and is the
                        // message on its own.
                        if let Some(format) = self.media_format {
                            self.start_song(format).await?;
                        }
                    } else if music && !playing {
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
                self.art_dirty = true;
            }
        }

        // An app name on its own is not a song, and the panel is better left
        // with the last song it was told than emptied by the play state.
        if !self.track.is_silent() {
            self.publish_song();
        }
        self.write_media().await
    }

    /// Tells the car what the module playing the song is doing.
    ///
    /// One message per state, on the command channel, and the line the log
    /// carries for it — in the car's own field names, so the two can be read
    /// side by side. Both states of a start go out this way, one after the
    /// other, before the media channel is told anything.
    pub(super) async fn report_music(&mut self, state: i32) -> Result<()> {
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

    /// Filter a fresh copy on every send, including explicit replays.
    pub(super) async fn write_media(&mut self) -> Result<()> {
        if !self.behavior.filters_media() {
            let cover = self
                .art
                .as_deref()
                .filter(|v| v.len() <= proto::MAX_ARTWORK)
                .unwrap_or_default();
            if self.art_dirty {
                self.status.artwork_changed(cover.to_vec());
                self.art_dirty = false;
            }
            if !self.subscriptions.media_enabled() || self.track.is_silent() {
                return Ok(());
            }
            let body = encode_media_info(&self.track, cover);
            return self.send(MEDIA_INFO, &body).await;
        }

        let mut track = self.track.clone();
        let mut art = self.art.clone();
        self.behavior.filter_media(&mut track, &mut art);

        let art_matches_self = art.as_deref() == self.art.as_deref();
        let valid_art = art.filter(|v| v.len() <= proto::MAX_ARTWORK);
        let cover = valid_art.as_deref().unwrap_or_default();

        if !self.subscriptions.media_enabled() || self.track.is_silent() {
            if !art_matches_self || self.art_dirty {
                self.status.artwork_changed(valid_art.unwrap_or_default());
                self.art_dirty = !art_matches_self;
            }
            return Ok(());
        }

        // Send status update before writing to the socket; encode first so
        // `valid_art` can be moved without an extra `to_vec()`.
        let body = encode_media_info(&track, cover);
        if !art_matches_self || self.art_dirty {
            self.status.artwork_changed(valid_art.unwrap_or_default());
            self.art_dirty = !art_matches_self;
        }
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
    pub(super) async fn send_progress(&mut self) -> Result<()> {
        if !self.subscriptions.media_enabled() {
            return Ok(());
        }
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
}

fn encode_media_info(track: &Track, cover: &[u8]) -> Vec<u8> {
    let song = track.song.as_deref().unwrap_or_default();
    let artist = track.artist.as_deref().unwrap_or_default();
    let album = track.album.as_deref().unwrap_or_default();
    // The source the car is given is a stamp, not the app: see
    // `proto::media_info`. The size rather than a flag, so this line and the
    // car's own can be put side by side: the panel takes the picture from
    // this message and nothing else, so a size that does not match is the
    // whole difference.
    //
    // `debug` rather than `info`: an app that puts its lyrics in the title
    // has the phone sending a new one per line, so this is per-event detail
    // however much it looks like one line per song.
    let source = proto::source_stamp();
    tracing::debug!(
        "carlife.msg.send service_type={} source={source} song={song:?} artist={artist:?} \
         album={album:?} albumArt_kb={:.1} duration={}",
        names::ServiceType(MEDIA_INFO),
        cover.len() as f64 / 1024.0,
        track.duration_s.unwrap_or(0)
    );
    proto::media_info(track, cover, &source)
}

/// Where the panel's bar belongs at `now`, from what the phone last said.
///
/// The phone's reading is where the song was when it said so, so what is told is
/// that reading plus the time since while the song is moving, and the reading
/// alone while it is not: a paused bar stays where it was put. A position past
/// the length is a song that has finished rather than one gone on, so it is held
/// there — the length being known only when the phone has said it.
pub(super) fn position_at(playhead: Playhead, now: Instant, length_s: Option<i32>) -> u32 {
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

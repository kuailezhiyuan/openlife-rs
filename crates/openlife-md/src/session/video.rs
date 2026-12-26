//! A single request budget for explicit demands, retries and idle refreshes.
use super::behavior::{KeyframeReason, SessionAction, SessionEvent, VideoEncoderState};
use super::{Encoder, Result, Sender, Session, HEARTBEAT, PROBE_WAIT};
use crate::outlet::Frame;
use crate::{frame, service::*};
use anyhow::Context;
use openlife_proto::transport::WriteStart;
use std::time::{Duration, Instant};
use tokio::time::Instant as TokioInstant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoRecovery {
    pub refresh_after: Duration,
    pub retry_interval: Duration,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoProfile {
    pub fixed_size: Option<crate::machine::Size>,
    pub pause_keepalive: Option<Duration>,
    pub recover_on_foreground: bool,
    pub max_frame_bytes: Option<usize>,
    pub queue: Option<crate::VideoQueueLimits>,
    /// Keyframe recovery schedule consumed by `StandardBehavior::set_video_recovery`
    /// (and `ProfileBehavior`); `Session` does not read this field from
    /// `SessionBehavior::video_profile()`.
    pub recovery: Option<VideoRecovery>,
}

enum Due {
    OnOpen,
    Request(Instant),
    Retry(Instant),
    Refresh(Instant),
}

#[derive(Default)]
pub(super) struct Keyframes {
    recovery: Option<VideoRecovery>,
    stream_open: bool,
    last_request: Option<Instant>,
    due: Option<Due>,
}

impl Keyframes {
    pub fn configure(&mut self, recovery: Option<VideoRecovery>) {
        if let Some(config) = recovery {
            assert!(
                !config.retry_interval.is_zero(),
                "keyframe retries require a positive interval"
            );
        }
        if self.recovery != recovery {
            self.recovery = recovery;
            // A pending demand (including RESET before channel identification)
            // still belongs to this stream. Only periodic work belongs to the policy.
            if matches!(self.due, Some(Due::Retry(_) | Due::Refresh(_))) {
                self.due = None;
            }
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        match self.due {
            Some(Due::Request(at) | Due::Retry(at) | Due::Refresh(at)) => Some(at),
            _ => None,
        }
    }

    pub fn on_event(&mut self, now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        use SessionEvent::*;
        let interval = self
            .recovery
            .map_or(Duration::from_secs(2), |r| r.retry_interval);
        let allowed = self.last_request.map_or(now, |last| last + interval);
        match event {
            VideoEncoder(VideoEncoderState::Paused | VideoEncoderState::Reset) => self.due = None,
            VideoStream(open) => {
                self.stream_open = open;
                self.due = (open && matches!(self.due, Some(Due::OnOpen)))
                    .then_some(Due::Request(allowed));
            }
            VideoIdrSent if self.stream_open => {
                self.due = self
                    .recovery
                    .map(|r| Due::Refresh((now + r.refresh_after).max(allowed)));
            }
            VideoKeyframeDemand(reason) => {
                let recover = self.recovery.is_some()
                    || matches!(
                        reason,
                        KeyframeReason::EncoderReset | KeyframeReason::FrameTooLarge
                    );
                if self.stream_open && (now >= allowed || recover) {
                    self.due = Some(Due::Request(allowed));
                } else if !self.stream_open && recover {
                    self.due = Some(Due::OnOpen);
                }
            }
            Tick { video_queue_empty } => {
                if matches!(self.due, Some(Due::Refresh(at)) if now >= at) {
                    self.due = Some(if video_queue_empty {
                        Due::Request(now)
                    } else {
                        Due::Refresh(now + Duration::from_millis(100))
                    });
                }
            }
            _ => return Vec::new(),
        }
        if matches!(self.due, Some(Due::Request(at) | Due::Retry(at)) if now >= at) {
            // Count the attempt even when the host fails to deliver the command.
            self.last_request = Some(now);
            self.due = self.recovery.map(|_| Due::Retry(now + interval));
            return vec![SessionAction::RequestKeyframe];
        }
        Vec::new()
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn start_video(&mut self) -> Result<()> {
        let now = TokioInstant::now();
        // Pictures produced during PAUSE never reached the decoder.
        if matches!(self.encoder, Encoder::Paused(_))
            && self.behavior.video_profile().recover_on_foreground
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

    pub(super) fn video_deadline(&self) -> Option<TokioInstant> {
        match self.encoder {
            Encoder::Playing(_) => Some(self.next_tick),
            Encoder::Paused(last) if self.car_version.is_some_and(|(major, _)| major >= 2) => self
                .behavior
                .video_profile()
                .pause_keepalive
                .map(|interval| last + interval),
            _ => None,
        }
    }

    pub(super) async fn tick(&mut self) -> Result<()> {
        if let Encoder::Paused(last) = &mut self.encoder {
            *last = TokioInstant::now();
            let timestamp = self.session_start.elapsed().as_millis() as u32;
            return self.send_frame(VIDEO_DATA, timestamp, &[]).await;
        }
        let idle = self
            .channel_touched
            .is_none_or(|touched| touched.elapsed() >= HEARTBEAT);
        if idle {
            self.channel_touched = Some(TokioInstant::now());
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
            .video_profile()
            .max_frame_bytes
            .map_or(protocol_limit, |limit| limit.min(protocol_limit))
    }

    pub(super) fn configure_video_queue(&self) {
        if let Some(video) = &self.feeds.as_ref().expect("live session").video {
            video.set_limits(
                self.behavior.video_profile().queue,
                self.video_frame_limit(),
            );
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
    pub(super) async fn send_video(
        &mut self,
        frame: Frame,
    ) -> Result<Option<(TokioInstant, WriteStart)>> {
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
            self.start_confirmed_chunk(chunk).await.map(Some)
        } else {
            self.send_chunk(chunk).await.map(|()| None)
        };
        match write {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tracing::warn!(%error, "carlife.video.queue_full");
                if self.behavior.video_profile().queue.is_some() && !frame.data.is_empty() {
                    self.awaiting_idr = true;
                }
                self.request_keyframe(KeyframeReason::TransportBackpressure)
                    .await?;
                Ok(None)
            }
            result => {
                let completion = result.context("send video frame")?;
                self.channel_touched = Some(TokioInstant::now());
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
}

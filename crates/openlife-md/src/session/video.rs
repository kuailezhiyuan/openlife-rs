//! Connection-local video observations and keyframe request routing.
use crate::link::{Delegate, Input};
use crate::outlet::{Video, VideoQueueSnapshot};
use openlife_proto::press::Command;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant};

/// How often the phone may be asked for a keyframe.
///
/// A car that restarts the encoder in quick succession would ask once per
/// restart, and every one of those is a request the phone answers by encoding a
/// picture that cannot be delivered either.
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);

/// The MD encoder gate and the host's screen stream are independent.
/// Neither flag establishes that a particular phone owns the stream.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct VideoState {
    pub encoding: bool,
    pub stream_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyframeReason {
    EncoderStart,
    /// The outlet coalesces bursts of lost dependent pictures.
    QueueDrop,
    /// The transport rejected a complete VIDEO_DATA message with WouldBlock.
    TransportBackpressure,
}

/// Ordered notifications for one external scheduler. No video bytes are copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VideoEvent {
    /// Includes repeated START. The request follows the foreground response.
    Started,
    Paused,
    Reset,
    KeyframeRequested(KeyframeReason),
}

/// Choose one request owner per connection in [Delegate::video].
#[derive(Debug, Default)]
pub enum KeyframeHandling {
    /// Check the screen stream and throttle Input::press to once per two seconds.
    #[default]
    Builtin,
    /// Forward raw demands before the stream check and throttle. The host owns
    /// gating, rate limiting and requesting a keyframe from the current source.
    /// Use a fresh channel per connection and continuously drain its unbounded
    /// receiver outside the writer. Stop on [VideoControl::closed] and discard
    /// stale events. A failed handoff switches this connection back to Builtin.
    External(mpsc::UnboundedSender<VideoEvent>),
}

/// Read-only view of the session that acquired the outlet's video queue.
#[derive(Clone)]
pub struct VideoControl {
    encoding: watch::Receiver<Option<bool>>,
    stream: watch::Receiver<bool>,
    queue: Arc<Video>,
}

impl VideoControl {
    /// Both flags are false once this connection ends.
    pub fn state(&self) -> VideoState {
        let stream_open = *self.stream.borrow();
        match *self.encoding.borrow() {
            Some(encoding) => VideoState {
                encoding,
                stream_open,
            },
            None => VideoState::default(),
        }
    }

    /// Excludes frames already taken by the writer and transport buffering.
    /// Check liveness after sampling so a reused outlet cannot leak new state.
    pub fn queue_snapshot(&self) -> Option<VideoQueueSnapshot> {
        let snapshot = self.queue.snapshot();
        self.encoding.borrow().map(|_| snapshot)
    }

    /// Resolves after all outlet receivers have been returned on EOF, error
    /// or cancellation, including before the handshake.
    pub async fn closed(&self) {
        let mut encoding = self.encoding.clone();
        while encoding.changed().await.is_ok() {}
    }
}

pub(super) struct Control {
    encoding: watch::Sender<Option<bool>>,
    handling: KeyframeHandling,
    stream: watch::Receiver<bool>,
    keyframe_asked: Option<Instant>,
}

impl Control {
    pub(super) fn new(
        queue: Arc<Video>,
        stream: watch::Receiver<bool>,
        delegate: &dyn Delegate,
    ) -> Self {
        let (encoding, rx) = watch::channel(Some(false));
        let handling = delegate.video(VideoControl {
            encoding: rx,
            stream: stream.clone(),
            queue,
        });
        Self {
            encoding,
            handling,
            stream,
            keyframe_asked: None,
        }
    }

    /// Invalidate snapshots now. Dropping the sender after the feeds are
    /// returned wakes closed() waiters at the safe reconnect boundary.
    pub(super) fn retire(&self) {
        self.encoding.send_replace(None);
    }

    pub(super) fn encoder(&mut self, event: VideoEvent) {
        self.encoding
            .send_replace(Some(event == VideoEvent::Started));
        self.forward(event);
    }

    pub(super) async fn request(&mut self, reason: KeyframeReason, input: &dyn Input) {
        if self.forward(VideoEvent::KeyframeRequested(reason)) {
            return;
        }
        // cp2cl f73ed161: a stream opened later starts with its own keyframe.
        // Count attempts, including failed ones. Suppressed demands never retry.
        if !*self.stream.borrow() {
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
        if let Err(e) = input.press(Command::KeyFrame).await {
            tracing::warn!("carlife.video.keyframe_request_failed err={e}");
        }
    }

    /// True only if the external scheduler accepted the notification.
    fn forward(&mut self, event: VideoEvent) -> bool {
        let KeyframeHandling::External(tx) = &self.handling else {
            return false;
        };
        match tx.send(event) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(?event, %error, "video scheduler closed, restoring built-in keyframe handling");
                self.handling = KeyframeHandling::Builtin;
                false
            }
        }
    }
}

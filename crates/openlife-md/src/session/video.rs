//! A single request budget for explicit demands, retries and idle refreshes.
use super::behavior::{KeyframeReason, SessionAction, SessionEvent, VideoEncoderState};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoRecovery {
    pub refresh_after: Duration,
    pub retry_interval: Duration,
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

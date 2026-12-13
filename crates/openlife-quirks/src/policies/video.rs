//! One keyframe scheduler per connection. The host owns the source and clock.
//! This policy never touches encoded data or changes frame admission.
use crate::VideoRecoveryConfig;
use openlife_md::VideoEvent;
use std::time::Duration;

/// Recheck a busy queue without polling every frame or spinning on a past deadline.
const QUEUE_RECHECK: Duration = Duration::from_millis(100);

/// Assign a fresh identity whenever a phone or its screen stream is replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceId(pub u64);

/// Opaque attempt identifier scoped to this connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Forward MD events in order. Started opens the gate. Its separate
    /// KeyframeRequested notification supplies the actual demand.
    Md(VideoEvent),
    /// The host has validated stream ownership. A different ID replaces the source.
    SourceAvailable(SourceId),
    SourceUnavailable(SourceId),
    /// Only for an IDR from the active phone admitted by the enabled video queue.
    PhoneIdrAccepted(SourceId),
    /// Report completion once, including failures and cancellations. The host
    /// reports errors to its caller or log. Only an IDR satisfies the demand.
    RequestFinished(RequestId),
    /// Sample the MD queue at the deadline, even if no new frame has arrived.
    Tick {
        queue_empty: bool,
    },
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    RequestKeyframe { source: SourceId, id: RequestId },
}

enum Demand {
    Idle,
    /// An accepted IDR schedules a future check, not an immediate request.
    CheckAt(Duration),
    /// Explicit demand and retries bypass the opportunistic empty-queue check.
    Pending,
}

pub struct VideoRecoveryPolicy {
    config: VideoRecoveryConfig,
    encoding: bool,
    source: Option<SourceId>,
    demand: Demand,
    allowed_at: Duration,
    in_flight: Option<RequestId>,
    sequence: u64,
}

impl VideoRecoveryPolicy {
    pub fn new(config: VideoRecoveryConfig) -> Self {
        Self {
            config,
            encoding: false,
            source: None,
            demand: Demand::Idle,
            allowed_at: Duration::ZERO,
            in_flight: None,
            sequence: 0,
        }
    }

    fn available_source(&self) -> Option<SourceId> {
        self.source
            .filter(|_| self.encoding && self.in_flight.is_none())
    }

    /// Absolute time on the host's monotonic timeline. Reschedule after each
    /// event. If a pause ended after a deadline, deliver an immediate tick.
    pub fn next_deadline(&self) -> Option<Duration> {
        self.available_source()?;
        match self.demand {
            Demand::Idle => None,
            Demand::CheckAt(at) => Some(at),
            Demand::Pending => Some(self.allowed_at),
        }
    }

    /// Pass nondecreasing times. Dispatch the returned action immediately and
    /// finish it even if its source retires. Use a new policy on reconnect.
    pub fn handle(&mut self, now: Duration, event: Event) -> Vec<Action> {
        match event {
            Event::Md(VideoEvent::Started) => self.encoding = true,
            Event::Md(VideoEvent::Paused | VideoEvent::Reset) => self.encoding = false,
            Event::Md(VideoEvent::KeyframeRequested(_)) => self.demand = Demand::Pending,
            Event::SourceAvailable(source) => {
                if self.source.replace(source).is_some_and(|old| old != source) {
                    self.demand = Demand::Idle;
                }
            }
            Event::SourceUnavailable(source) if self.source == Some(source) => {
                self.source = None;
                self.demand = Demand::Idle;
            }
            Event::PhoneIdrAccepted(source) if self.source == Some(source) && self.encoding => {
                let delay = Duration::from_millis(self.config.refresh_after_ms.get());
                // Sample backlog only when a refresh could actually be issued.
                self.demand = Demand::CheckAt(now.saturating_add(delay).max(self.allowed_at));
            }
            Event::RequestFinished(id) if self.in_flight == Some(id) => {
                self.in_flight = None;
            }
            Event::Tick { queue_empty } => {
                if self.available_source().is_some()
                    && matches!(self.demand, Demand::CheckAt(at) if now >= at)
                {
                    self.demand = if queue_empty {
                        Demand::Pending
                    } else {
                        Demand::CheckAt(now.saturating_add(QUEUE_RECHECK))
                    };
                }
            }
            Event::Disconnected => {
                // Retire outstanding tokens even if the host reuses this instance.
                *self = Self {
                    sequence: self.sequence,
                    ..Self::new(self.config)
                };
            }
            // Late source notifications, stale receipts and future MD events.
            _ => return Vec::new(),
        }
        self.dispatch(now).into_iter().collect()
    }

    fn dispatch(&mut self, now: Duration) -> Option<Action> {
        let source = self.available_source()?;
        if !matches!(self.demand, Demand::Pending) || now < self.allowed_at {
            return None;
        }
        self.sequence += 1;
        let id = RequestId(self.sequence);
        self.in_flight = Some(id);
        self.allowed_at = now.saturating_add(Duration::from_millis(
            self.config.min_request_interval_ms.get(),
        ));
        Some(Action::RequestKeyframe { source, id })
    }
}

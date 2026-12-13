//! NAVI ownership and rearm decisions, independent of maneuver rendering.
//! Protocol reference: HeadSwap c531d545, AaBridge (h137). The post-END
//! holding interval comes from P2L. All times use the caller's monotonic clock.
use super::navigation::RouteId;
use crate::NaviModuleConfig;
use openlife_md::NavigationStatus::{self, Idle, Running};
use std::time::Duration;

enum Prompt {
    Off,
    Playing,
    Tail(Duration),
}

pub(super) struct NaviModule {
    pub config: Option<NaviModuleConfig>,
    prompt: Prompt,
    status: NavigationStatus,
    announced: Option<RouteId>,
    // An external Running observation carries no timestamp or ownership.
    raised_at: Option<Duration>,
    shown_since_raise: bool,
}

impl NaviModule {
    pub fn new(config: Option<NaviModuleConfig>) -> Self {
        Self {
            config,
            prompt: Prompt::Off,
            status: Idle,
            announced: None,
            raised_at: None,
            shown_since_raise: false,
        }
    }

    pub fn start_prompt(&mut self) {
        if self.config.is_some() {
            self.prompt = Prompt::Playing;
        }
    }

    pub fn end_prompt(&mut self, now: Duration) {
        if let Prompt::Playing = self.prompt {
            self.prompt = match self.config {
                Some(c) if c.tts_hangover_ms > 0 => {
                    Prompt::Tail(now.saturating_add(Duration::from_millis(c.tts_hangover_ms)))
                }
                _ => Prompt::Off,
            };
        }
    }

    pub fn next_deadline(&self) -> Option<Duration> {
        match self.prompt {
            Prompt::Tail(at) => Some(at),
            _ => None,
        }
    }

    pub fn tick(&mut self, now: Duration) {
        if self.next_deadline().is_some_and(|at| now >= at) {
            self.prompt = Prompt::Off;
        }
    }

    pub fn held_by_tts(&self) -> bool {
        !matches!(self.prompt, Prompt::Off)
    }

    pub fn observe(&mut self, status: NavigationStatus) {
        self.status = status;
        if status == Idle {
            self.announced = None;
            self.raised_at = None;
        }
    }

    pub fn applied(&mut self, now: Duration, status: NavigationStatus, route: Option<RouteId>) {
        if status == Running {
            if self.status == Idle {
                self.raised_at = Some(now);
                self.shown_since_raise = false;
            }
            self.announced = route;
        }
        self.observe(status);
    }

    pub fn consume(&mut self) {
        self.shown_since_raise = true;
    }

    /// Decide once, before asking for a queue slot. A pending SHOW must
    /// complete first since its success consumes the same edge.
    pub fn try_reuse(&mut self, now: Duration, route: RouteId) {
        if self.announced == Some(route) || self.shown_since_raise {
            return;
        }
        if let (Some(raised), Some(config)) = (self.raised_at, self.config) {
            if now.saturating_sub(raised) < Duration::from_millis(config.fresh_rearm_window_ms) {
                self.announced = Some(route);
                self.consume();
            }
        }
    }

    pub fn intent(&self, route: Option<RouteId>, retrigger: bool) -> Option<NavigationStatus> {
        if route.is_some() && route != self.announced {
            return Some(if self.status == Running && retrigger {
                Idle
            } else {
                Running
            });
        }
        if self.status == Idle && self.held_by_tts() {
            return Some(Running);
        }
        if route.is_none()
            && !self.held_by_tts()
            && (self.raised_at.is_some() || self.announced.is_some())
        {
            return Some(Idle);
        }
        None
    }

    pub fn running(&self) -> bool {
        self.status == Running
    }
}

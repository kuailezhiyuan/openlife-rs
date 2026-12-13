//! One HUD controller per connection. The host owns the clock, submission
//! and subscription event stream. No command is assumed to have succeeded.
use crate::NavigationConfig;
pub use openlife_md::NavigationCommand as Action;
use openlife_md::{
    link, NavigationResult,
    NavigationStatus::{self, Idle, Running},
    NavigationSubscription, NextTurn, TurnDetail,
};
use std::time::Duration;

const SHOW: i32 = 1;
const HIDE: i32 = 3;

/// Host identity, unique across routes and phone sources in this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    RouteStarted(RouteId),
    /// Full maneuver snapshot, including the host's SHOW or UPDATE action.
    TurnChanged(RouteId, NextTurn),
    TurnHidden(RouteId),
    RouteEnded(RouteId),
    /// A module transition made outside this controller.
    ModuleChanged(NavigationStatus),
    Subscription(NavigationSubscription),
    /// Feedback for the one outstanding action.
    Result(NavigationResult),
    /// Submission failed before admission. Retry on Ready.
    QueueFull,
    /// The session is ready or queue capacity is available again.
    Ready,
    Tick,
    SourceChanged,
    Disconnected,
}

impl Event {
    /// Only effective TBT notifications affect this controller. Raw subscription
    /// messages (including media) must not be counted a second time.
    pub fn from_md(event: &link::Event) -> Option<Self> {
        match event {
            link::Event::NavigationReady => Some(Self::Ready),
            link::Event::NavigationSubscription(s) => Some(Self::Subscription(*s)),
            _ => None,
        }
    }
}

/// Keep just enough context to reconcile a receipt with newer input.
enum Pending {
    Module(NavigationStatus, Option<RouteId>),
    Turn { route: RouteId, show: bool },
    Hide(Clear, Option<RouteId>),
}

// A new maneuver supersedes an ordinary HIDE. A phone replacement
// requires a separate clear even if the new phone is already navigating.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Clear {
    Maneuver,
    Source,
}

#[derive(Default)]
struct Hud {
    latest_turn: Option<NextTurn>,
    needs_show: bool,
    dirty: bool,
    hide_pending: Option<Clear>,
    visible: bool,
}

impl Hud {
    fn hide(&mut self) {
        if self.latest_turn.take().is_some() || self.visible {
            self.hide_pending.get_or_insert(Clear::Maneuver);
        }
        self.dirty = false;
        self.needs_show = false;
    }
}

/// Per-connection state. The current route and the last route announced to
/// the HU can differ until the corresponding module command is accepted.
pub struct NavigationPolicy {
    config: Option<NavigationConfig>,
    route: Option<RouteId>,
    announced: Option<RouteId>,
    module: NavigationStatus,
    subscription: NavigationSubscription,
    deadline: Option<Duration>,
    hud: Hud,
    pending: Option<Pending>,
    issued_sequence: u64,
    ready: bool,
}

impl NavigationPolicy {
    pub fn new(config: NavigationConfig) -> Self {
        Self::for_profile(Some(config))
    }

    pub(crate) fn for_profile(config: Option<NavigationConfig>) -> Self {
        Self {
            config,
            route: None,
            announced: None,
            module: Idle,
            subscription: NavigationSubscription::default(),
            deadline: None,
            hud: Hud::default(),
            pending: None,
            issued_sequence: 0,
            ready: true,
        }
    }

    /// A late channel match changes future decisions without replaying the
    /// handshake or losing the connection's current subscription.
    pub(crate) fn configure(&mut self, config: Option<NavigationConfig>) {
        if self.config != config {
            self.config = config;
            self.deadline = None;
            if config.is_none() {
                self.hud.needs_show = self.hud.dirty
                    && self
                        .hud
                        .latest_turn
                        .as_ref()
                        .is_some_and(|t| t.action == SHOW);
            }
        }
    }

    /// Absolute deadline on the host's monotonic timeline. Deliver Tick then.
    pub fn next_deadline(&self) -> Option<Duration> {
        self.deadline
    }

    /// Returns at most one action. Return exactly one Result or QueueFull for
    /// each action before executing another. For Applied, supply the host's
    /// commit time as `now`. After Disconnected discard old receipts and events.
    ///
    /// # Panics
    /// Result and QueueFull require an outstanding action.
    pub fn handle(&mut self, now: Duration, event: Event) -> Vec<Action> {
        match event {
            Event::RouteStarted(id) if self.route != Some(id) => {
                self.route = Some(id);
                self.deadline = None;
                // A replacement phone can start its route before the old
                // module's Idle receipt. Its first SHOW must follow the clear.
                self.hud = Hud {
                    hide_pending: self.hud.hide_pending.filter(|c| *c == Clear::Source),
                    visible: self.hud.visible,
                    needs_show: self.config.is_some(),
                    ..Hud::default()
                };
            }
            Event::TurnChanged(id, turn) if self.route == Some(id) => {
                if turn.action == HIDE {
                    self.hud.hide();
                } else {
                    if self.hud.hide_pending == Some(Clear::Maneuver) {
                        self.hud.hide_pending = None;
                    }
                    self.hud.needs_show |= turn.action == SHOW
                        || (self.config.is_some() && self.hud.latest_turn.is_none());
                    self.hud.latest_turn = Some(turn);
                    self.hud.dirty = true;
                }
            }
            Event::TurnHidden(id) if self.route == Some(id) => self.hud.hide(),
            Event::RouteEnded(id) if self.route == Some(id) => self.end_route(),
            Event::SourceChanged => {
                self.end_route();
                if self.hud.hide_pending.is_some() {
                    self.hud.hide_pending = Some(Clear::Source);
                }
            }
            Event::Disconnected => *self = Self::for_profile(self.config),
            Event::ModuleChanged(status) => {
                self.module = status;
                if status == Idle {
                    self.announced = None;
                    self.deadline = None;
                    self.hud.needs_show |= self.config.is_some();
                }
            }
            Event::Subscription(s) => self.observe(s),
            Event::Result(result) => self.complete(now, result),
            Event::QueueFull => self.retry(),
            Event::Ready => self.ready = true,
            Event::Tick => {}
            // Duplicate route start or a late event for a retired route.
            Event::RouteStarted(_)
            | Event::TurnChanged(..)
            | Event::TurnHidden(_)
            | Event::RouteEnded(_) => return vec![],
        }
        if self.deadline.is_some_and(|at| now >= at) {
            self.deadline = None;
            self.hud.needs_show = true;
        }
        let action = self.next_action();
        if action.is_some() {
            // Consume readiness on issue, not on rejection. A Ready event
            // can arrive before the host delivers the NotReady receipt.
            self.ready = false;
            self.issued_sequence = self.subscription.sequence;
        }
        action.into_iter().collect()
    }

    fn end_route(&mut self) {
        self.route = None;
        self.deadline = None;
        self.hud.hide();
    }

    fn observe(&mut self, s: NavigationSubscription) {
        if s.sequence > self.subscription.sequence {
            self.subscription = s;
            self.deadline = None;
            if s.active && self.config.is_some() {
                self.hud.needs_show = true;
            }
        }
    }

    fn retry(&mut self) {
        match self.pending.take().expect("feedback requires an action") {
            Pending::Turn { route, show }
                if self.route == Some(route) && self.hud.latest_turn.is_some() =>
            {
                self.hud.needs_show |= show;
                self.hud.dirty = true;
            }
            Pending::Hide(clear, route)
                if clear == Clear::Source
                    || (route == self.route && self.hud.latest_turn.is_none()) =>
            {
                self.hud.hide_pending.get_or_insert(clear);
            }
            _ => {} // Recompute module intent from the current route.
        }
    }

    fn complete(&mut self, now: Duration, result: NavigationResult) {
        let commit = match result {
            NavigationResult::Applied(c) => c,
            NavigationResult::NotReady => return self.retry(),
            NavigationResult::NotSubscribed => {
                // A STOP may have invalidated the command. Wait for the next
                // effective notification unless a newer START already arrived.
                self.ready = true;
                self.retry();
                if self.subscription.sequence == self.issued_sequence {
                    self.subscription.active = false;
                    self.deadline = None;
                }
                return;
            }
        };
        let pending = self.pending.take().expect("feedback requires an action");
        self.observe(commit.subscription);
        self.ready = true;
        match pending {
            Pending::Turn { route, show } => {
                self.hud.visible = true;
                if self.route.is_none() {
                    self.hud.hide_pending.get_or_insert(Clear::Maneuver);
                }
                // This SHOW already covers any START observed at submission.
                // Keep a replay requested by a newer START or changed snapshot.
                if show
                    && self.route == Some(route)
                    && !self.hud.dirty
                    && self.subscription.sequence == commit.subscription.sequence
                {
                    self.hud.needs_show = false;
                }
            }
            Pending::Hide(..) => {
                self.hud.visible = false;
                self.hud.hide_pending = None;
            }
            Pending::Module(status, route) => {
                self.module = status;
                self.announced = if status == Running { route } else { None };
                let Some(config) = self.config else { return };
                if status == Running
                    && self.route == route
                    && commit.subscription.active
                    && self.subscription.sequence == commit.subscription.sequence
                {
                    self.deadline = Some(now.saturating_add(Duration::from_millis(
                        config.stale_subscription_timeout_ms,
                    )));
                }
            }
        }
    }

    fn next_action(&mut self) -> Option<Action> {
        if !self.ready || self.pending.is_some() {
            return None;
        }
        if self.route != self.announced {
            let status = if self.route.is_none()
                || (self.module == Running && self.config.is_some_and(|c| c.retrigger_on_new_route))
            {
                Idle
            } else {
                Running
            };
            self.pending = Some(Pending::Module(status, self.route));
            return Some(Action::SetModule(status));
        }
        if !self.subscription.active {
            if self.config.is_none() {
                // Direct mode never replays on START. Keep only the snapshot
                // in case statistics identify a replaying profile later.
                self.hud.dirty = false;
                self.hud.needs_show = false;
                self.hud.hide_pending = None;
            }
            return None;
        }
        if let Some(clear) = self.hud.hide_pending.take() {
            self.pending = Some(Pending::Hide(clear, self.route));
            return Some(Action::SendTurn(NextTurn {
                action: HIDE,
                next_turn: 0x18,
                road_name: String::new(),
                total_distance: 0,
                remaining_distance: 0,
                detail: TurnDetail::TimeSeconds(0),
            }));
        }
        let show = self.hud.needs_show;
        if self.deadline.is_some() || !(self.hud.dirty || show) {
            return None;
        }
        let mut turn = self.hud.latest_turn.clone()?;
        if show {
            turn.action = SHOW;
        }
        self.hud.dirty = false;
        self.hud.needs_show = false;
        self.pending = Some(Pending::Turn {
            route: self.route.expect("turn belongs to a route"),
            show,
        });
        Some(Action::SendTurn(turn))
    }
}

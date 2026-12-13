//! One HUD controller per connection. The host owns the clock, submission
//! and subscription event stream. No command is assumed to have succeeded.
use super::navi_module::NaviModule;
use crate::{NavigationConfig, Profile};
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
    /// First PCM is ready. Hold INIT until tts_ready() returns true.
    TtsStarting,
    /// The complete Ch4 END was written at the supplied event time.
    TtsEndWritten,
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
#[derive(Clone, Copy)]
enum Pending {
    Module(NavigationStatus, Option<RouteId>),
    Turn {
        route: RouteId,
        show: bool,
        clear_on_commit: bool,
    },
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
    // A previous maneuver can still be visible after the snapshot changes.
    visible: bool,
    latest_displayed: bool,
    replay_end: bool,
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
    module: NaviModule,
    subscription: NavigationSubscription,
    deadline: Option<Duration>,
    hud: Hud,
    pending: Option<Pending>,
    issued_sequence: u64,
    ready: bool,
}

impl NavigationPolicy {
    /// HUD only. Use [Self::from_profile] to include Ch4 ownership.
    pub fn new(config: NavigationConfig) -> Self {
        Self::build(Some(config), NaviModule::new(None))
    }

    /// Load both the HUD settings and the optional shared module policy.
    pub fn from_profile(profile: &Profile) -> Self {
        Self::build(profile.navigation, NaviModule::new(profile.navi_module))
    }

    pub(crate) fn for_profile(profile: Option<&Profile>) -> Self {
        match profile {
            Some(profile) => Self::from_profile(profile),
            None => Self::build(None, NaviModule::new(None)),
        }
    }

    fn build(config: Option<NavigationConfig>, module: NaviModule) -> Self {
        Self {
            config,
            route: None,
            module,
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
    pub(crate) fn configure(&mut self, profile: Option<&Profile>) {
        self.module.config = profile.and_then(|p| p.navi_module);
        let config = profile.and_then(|p| p.navigation);
        if self.config != config {
            if self.config.is_none()
                && self.route.is_some()
                && self.hud.latest_turn.is_some()
                && self.subscription.active
                && !self.hud.latest_displayed
            {
                self.hud.needs_show = true;
            }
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
            .into_iter()
            .chain(self.module.next_deadline())
            .min()
    }

    /// A module change in flight can still turn Running into Idle.
    pub fn tts_ready(&self) -> bool {
        !self.module.held_by_tts()
            || (self.module.running()
                && !matches!(self.pending, Some(Pending::Module(..)))
                && self.module_intent().is_none())
    }

    fn module_intent(&self) -> Option<NavigationStatus> {
        self.module.intent(
            self.route,
            self.config.is_some_and(|c| c.retrigger_on_new_route),
        )
    }

    /// Returns at most one action. Return exactly one Result or QueueFull for
    /// each action before executing another. For Applied, supply the host's
    /// commit time as `now`. After Disconnected discard old receipts and events.
    ///
    /// # Panics
    /// Result and QueueFull require an outstanding action.
    pub fn handle(&mut self, now: Duration, event: Event) -> Vec<Action> {
        self.update(now, event);
        self.dispatch().into_iter().collect()
    }

    // The async driver may consume multiple inputs while awaiting capacity.
    // No action becomes pending until dispatch has a slot for it.
    pub(crate) fn update(&mut self, now: Duration, event: Event) {
        match event {
            Event::RouteStarted(id) if self.route != Some(id) => {
                self.route = Some(id);
                // Reuse also preserves the original START sequence and timeout.
                if self.module.config.is_none() {
                    self.deadline = None;
                }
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
                    self.hud.latest_displayed = false;
                    self.hud.latest_turn = Some(turn);
                    self.hud.dirty = true;
                }
            }
            Event::TurnHidden(id) if self.route == Some(id) => self.hud.hide(),
            Event::RouteEnded(id) if self.route == Some(id) => {
                self.end_route();
                self.hud.replay_end = true;
            }
            Event::SourceChanged => {
                self.end_route();
                self.hud.replay_end = false;
                // An earlier route may have lost its snapshot while its command
                // was still in flight. Clear it only if the writer accepts it.
                if let Some(Pending::Turn {
                    clear_on_commit, ..
                }) = &mut self.pending
                {
                    *clear_on_commit = true;
                }
                if self.hud.hide_pending.is_some() {
                    self.hud.hide_pending = Some(Clear::Source);
                }
            }
            Event::Disconnected => {
                *self = Self::build(self.config, NaviModule::new(self.module.config))
            }
            Event::TtsStarting => self.module.start_prompt(),
            Event::TtsEndWritten => self.module.end_prompt(now),
            Event::ModuleChanged(status) => {
                self.module.observe(status);
                if status == Idle {
                    self.deadline = None;
                    self.hud.needs_show |= self.config.is_some();
                }
            }
            Event::Subscription(s) => self.observe(s),
            Event::Result(result) => self.complete(now, result),
            Event::QueueFull => self.retry(),
            Event::Ready => self.ready = true,
            Event::Tick => {
                self.module.tick(now);
                if self.deadline.is_some_and(|at| now >= at) {
                    self.deadline = None;
                    self.hud.needs_show = true;
                }
            }
            // Duplicate route start or a late event for a retired route.
            Event::RouteStarted(_)
            | Event::TurnChanged(..)
            | Event::TurnHidden(_)
            | Event::RouteEnded(_) => return,
        }
        // HIDE and UPDATE cannot consume a rise. Decide at route arrival,
        // even when one of those writes is still outstanding.
        if !matches!(
            self.pending,
            Some(Pending::Module(..) | Pending::Turn { show: true, .. })
        ) {
            if let Some(route) = self.route {
                if self.config.is_some_and(|c| c.retrigger_on_new_route) {
                    self.module.try_reuse(now, route);
                }
            }
        }
        if !self.subscription.active && self.config.is_none() && self.pending.is_none() {
            // Direct mode retains the snapshot for a late profile match only.
            self.hud.dirty = false;
            self.hud.needs_show = false;
            self.hud.hide_pending = None;
        }
    }

    fn end_route(&mut self) {
        self.route = None;
        // With sharing enabled the timeout belongs to the rise. An Idle
        // intent can still be displaced before the writer submits it.
        if self.module.config.is_none() {
            self.deadline = None;
        }
        self.hud.hide();
    }

    fn observe(&mut self, s: NavigationSubscription) {
        if s.sequence > self.subscription.sequence {
            self.subscription = s;
            self.deadline = None;
            if s.active && self.config.is_some() {
                if self.hud.replay_end {
                    self.hud.hide_pending.get_or_insert(Clear::Maneuver);
                } else {
                    self.hud.needs_show = true;
                }
            }
        }
    }

    fn retry(&mut self) {
        match self.pending.take().expect("feedback requires an action") {
            Pending::Turn { route, show, .. }
                if self.route == Some(route) && self.hud.latest_turn.is_some() =>
            {
                self.hud.needs_show |= show;
                self.hud.dirty = true;
            }
            Pending::Hide(Clear::Source, _) => self.hud.hide_pending = Some(Clear::Source),
            Pending::Hide(Clear::Maneuver, route)
                if route == self.route && self.hud.latest_turn.is_none() =>
            {
                self.hud.hide_pending.get_or_insert(Clear::Maneuver);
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
            Pending::Turn {
                route,
                show,
                clear_on_commit,
            } => {
                if show {
                    self.module.consume();
                }
                self.hud.visible = true;
                self.hud.latest_displayed = self.route == Some(route) && !self.hud.dirty;
                if clear_on_commit {
                    self.hud.hide_pending = Some(Clear::Source);
                } else if self.route.is_none() {
                    self.hud.hide_pending.get_or_insert(Clear::Maneuver);
                }
                // This SHOW already covers any START observed at submission.
                // Keep a replay requested by a newer START or changed snapshot.
                if show
                    && self.hud.latest_displayed
                    && self.subscription.sequence == commit.subscription.sequence
                {
                    self.hud.needs_show = false;
                }
            }
            Pending::Hide(..) => {
                self.hud.visible = false;
                self.hud.latest_displayed = false;
                // A START after this HIDE was committed still needs its replay.
                if !self.hud.replay_end
                    || self.subscription.sequence == commit.subscription.sequence
                {
                    self.hud.hide_pending = None;
                }
            }
            Pending::Module(status, route) => {
                self.module.applied(now, status, route);
                self.deadline = None;
                let Some(config) = self.config else { return };
                if status == Running
                    && (self.route == route || self.module.config.is_some())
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

    pub(crate) fn wants_slot(&self) -> bool {
        self.intent().is_some()
    }

    fn intent(&self) -> Option<Pending> {
        if !self.ready || self.pending.is_some() {
            return None;
        }
        if let Some(status) = self.module_intent() {
            return Some(Pending::Module(status, self.route));
        }
        if !self.subscription.active {
            return None;
        }
        if let Some(clear) = self.hud.hide_pending {
            return Some(Pending::Hide(clear, self.route));
        }
        if self.deadline.is_some() || !(self.hud.dirty || self.hud.needs_show) {
            return None;
        }
        self.hud.latest_turn.as_ref()?;
        Some(Pending::Turn {
            route: self.route.expect("turn belongs to a route"),
            show: self.hud.needs_show,
            clear_on_commit: false,
        })
    }

    pub(crate) fn dispatch(&mut self) -> Option<Action> {
        let pending = self.intent()?;
        self.pending = Some(pending);
        // A Ready event can arrive before a delayed NotReady receipt.
        self.ready = false;
        self.issued_sequence = self.subscription.sequence;
        Some(match pending {
            Pending::Module(status, _) => Action::SetModule(status),
            Pending::Hide(..) => {
                self.hud.hide_pending = None;
                Action::SendTurn(NextTurn {
                    action: HIDE,
                    next_turn: 0x18,
                    road_name: String::new(),
                    total_distance: 0,
                    remaining_distance: 0,
                    detail: TurnDetail::TimeSeconds(0),
                })
            }
            Pending::Turn { show, .. } => {
                let mut turn = self.hud.latest_turn.clone().expect("pending maneuver");
                if show {
                    turn.action = SHOW;
                }
                self.hud.dirty = false;
                self.hud.needs_show = false;
                Action::SendTurn(turn)
            }
        })
    }
}

use crate::{honda, resolve, Hud, Profile};
use openlife_md::{
    HostNavigation, InputEvent, NavigationStatus, NextTurn, Point, RouteId, SessionAction,
    SessionBehavior, SessionEvent, StandardBehavior, Subscriptions,
};
use std::time::Instant;

/// Create one per connection in `Delegate::behavior`. The HU can query the
/// host's subscriptions before it reports its channel.
pub struct ProfileBehavior {
    profile: Profile,
    standard: StandardBehavior,
    subscriptions: Subscriptions,
    held: Option<(Point, Instant)>,
    hud: HudState,
}

#[derive(Default)]
struct HudState {
    latest: Option<(RouteId, NextTurn)>,
    sent: Option<Instant>,
    due: Option<Instant>,
    waiting_start: bool,
}

impl ProfileBehavior {
    pub fn new(subscriptions: Subscriptions) -> Self {
        Self {
            profile: Profile::generic(),
            standard: StandardBehavior::default(),
            subscriptions,
            held: None,
            hud: HudState::default(),
        }
    }

    pub fn profile(&self) -> Profile {
        self.profile
    }

    fn send_turn(&mut self, now: Instant, show: bool) -> Vec<SessionAction> {
        self.hud.due = None;
        self.hud.waiting_start = false;
        let Some((route, turn)) = &self.hud.latest else {
            return Vec::new();
        };
        let mut copy = turn.clone();
        if show {
            copy.action = 1;
        }
        copy.road_name = honda::cluster_road(&copy.road_name, copy.next_turn);
        let actions = self.standard.on_event(
            now,
            SessionEvent::Host(HostNavigation::TurnChanged(*route, copy)),
        );
        if !actions.is_empty() {
            self.hud.sent = Some(now);
        }
        actions
    }

    fn update_turn(
        &mut self,
        now: Instant,
        config: Hud,
        route: RouteId,
        turn: NextTurn,
    ) -> Vec<SessionAction> {
        let same = self.hud.latest.as_ref().is_some_and(|(id, last)| {
            *id == route && last.next_turn == turn.next_turn && last.road_name == turn.road_name
        });
        let update = turn.action == 2;
        self.hud.latest = Some((route, turn));
        if self.hud.waiting_start {
            return Vec::new();
        }
        if let Some(sent) = self.hud.sent {
            if now >= sent + config.rearm_after {
                // Honda only takes a fresh SHOW after NAVI 0 -> 1. Allow a
                // repeated START to arrive before using the existing subscription.
                self.hud.waiting_start = true;
                self.hud.due = Some(now + config.resubscribe_timeout);
                return vec![
                    SessionAction::SetNaviModule(NavigationStatus::Idle),
                    SessionAction::SetNaviModule(NavigationStatus::Running),
                ];
            }
            if same && update && now < sent + config.update_interval {
                self.hud.due = Some(sent + config.update_interval);
                return Vec::new();
            }
        }
        self.send_turn(now, !same)
    }
}

impl SessionBehavior for ProfileBehavior {
    fn subscriptions(&self) -> Subscriptions {
        self.subscriptions
    }

    fn max_video_frame_bytes(&self) -> Option<usize> {
        self.profile.video.max_frame_bytes
    }

    fn accept_input(&mut self, now: Instant, event: &InputEvent) -> bool {
        let Some(window) = self.profile.duplicate_down_window else {
            return true;
        };
        match event {
            InputEvent::Action {
                touch,
                second: None,
            } if touch.action == 0 => {
                let point = Point {
                    x: touch.x,
                    y: touch.y,
                };
                if self
                    .held
                    .is_some_and(|(last, at)| point == last && now.duration_since(at) <= window)
                {
                    return false;
                }
                self.held = Some((point, now));
            }
            InputEvent::Key(_) => {}
            InputEvent::Action {
                touch,
                second: None,
            } if touch.action == 2 => {}
            _ => self.held = None,
        }
        true
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.standard
            .next_deadline()
            .into_iter()
            .chain(self.hud.due)
            .min()
    }

    fn on_event(&mut self, now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        if let SessionEvent::ChannelId(channel) = &event {
            let profile = resolve(channel.as_deref());
            if profile != self.profile {
                self.held = None;
                self.hud = HudState::default();
                self.profile = profile;
                self.standard.set_video_recovery(profile.video.recovery);
            }
        }
        if let Some(config) = self.profile.hud {
            use HostNavigation::*;
            use SessionEvent::*;
            match event {
                Host(TurnChanged(route, turn)) if matches!(turn.action, 1 | 2) => {
                    return self.update_turn(now, config, route, turn);
                }
                Host(_) => self.hud = HudState::default(),
                TbtSubscription(active) => {
                    let actions = self.standard.on_event(now, event);
                    if active {
                        return self.send_turn(now, true);
                    }
                    self.hud.sent = None;
                    self.hud.due = None;
                    self.hud.waiting_start = false;
                    return actions;
                }
                Tick { .. } if self.hud.due.is_some_and(|at| at <= now) => {
                    let mut actions = self.standard.on_event(now, event);
                    actions.extend(self.send_turn(now, self.hud.waiting_start));
                    return actions;
                }
                _ => {}
            }
        }
        self.standard.on_event(now, event)
    }
}

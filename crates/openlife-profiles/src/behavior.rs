use crate::{explain_profile, honda, resolve, Hud, Profile, VideoProfile};
use openlife_md::{
    AudioProfile, Command, HostNavigation, InputEvent, ModuleControl, NavigationStatus, NextTurn,
    Point, RouteId, SessionAction, SessionBehavior, SessionEvent, StandardBehavior, Subscriptions,
};
use std::time::{Duration, Instant};

/// Create one per connection in `Delegate::behavior`. The HU can query the
/// host's subscriptions before it reports its channel.
pub struct ProfileBehavior {
    profile: Profile,
    reported_channel: Option<String>,
    profile_locked: bool,
    profile_mismatch: bool,
    standard: StandardBehavior,
    subscriptions: Subscriptions,
    held: Option<(Point, Instant)>,
    hud: HudState,
    video_config: Option<Box<VideoConfig>>,
    audio_config: Option<Box<AudioConfig>>,
    bluetooth_music: bool,
}

type VideoConfig = dyn Fn(&mut VideoProfile) + Send + Sync;
type AudioConfig = dyn Fn(&mut AudioProfile) + Send + Sync;

#[derive(Default)]
struct HudState {
    route: Option<RouteId>,
    tts_holds_navi: bool,
    focus_nudged: bool,
    // A pending maneuver invalidates the replay cache, but the last sent
    // card remains visible until a hide, STOP or route end.
    latest: Option<NextTurn>,
    sent: Option<(Instant, NextTurn)>,
    due: Option<Instant>,
}

impl HudState {
    fn active(&self) -> bool {
        self.route.is_some() || self.tts_holds_navi
    }

    fn set_route(&mut self, route: Option<RouteId>) {
        if self.route != route {
            self.clear_turn();
            self.focus_nudged = false;
            self.route = route;
        }
    }

    fn clear_turn(&mut self) {
        self.latest = None;
        self.sent = None;
        self.due = None;
    }

    fn clear_route(&mut self) {
        self.route = None;
        self.focus_nudged = false;
        self.clear_turn();
    }

    fn send_turn(&mut self, now: Instant, standard: &mut StandardBehavior) -> Vec<SessionAction> {
        let Some(latest) = self.latest.as_ref() else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        // Honda Swift Session.nudgeNavigationFocus: reacquire focus once per
        // route before SHOW. A START echo must not trigger another nudge.
        if !self.focus_nudged {
            self.focus_nudged = true;
            actions.push(SessionAction::SetNaviModule(NavigationStatus::Running));
        }
        let show = self.sent.is_none();
        let turn = NextTurn {
            action: if show { 1 } else { latest.action },
            next_turn: latest.next_turn,
            road_name: honda::cluster_road(&latest.road_name, latest.next_turn),
            total_distance: latest.total_distance,
            remaining_distance: latest.remaining_distance,
            detail: latest.detail.clone(),
        };
        self.sent = Some((now, latest.clone()));
        self.due = None;
        actions.push(standard.send_turn(turn));
        actions
    }

    fn update_turn(
        &mut self,
        now: Instant,
        config: Hud,
        standard: &mut StandardBehavior,
        route: RouteId,
        mut turn: NextTurn,
    ) -> Vec<SessionAction> {
        let was_active = self.active();
        self.set_route(Some(route));
        let mut actions = Vec::new();
        if !was_active {
            actions.push(SessionAction::SetNaviModule(NavigationStatus::Running));
        }
        // Compare content independently of the host's SHOW/UPDATE choice.
        turn.action = 2;
        let previous = self.latest.replace(turn);
        if !standard.tbt_active() {
            return actions;
        }
        if let (Some(previous), Some((at, sent))) = (previous, &self.sent) {
            let current = self.latest.as_ref().unwrap();
            if current == sent {
                // A pending distance change may have reverted to the displayed value.
                self.due = None;
                return actions;
            }
            let interval = if previous.next_turn == current.next_turn
                && previous.road_name == current.road_name
                && current
                    .remaining_distance
                    .saturating_sub(previous.remaining_distance)
                    < 40
            {
                // HeadSwap's 40 m jump bypasses distance throttling only.
                config.update_interval
            } else {
                Duration::ZERO
            };
            if now < *at + interval {
                self.due = Some(*at + interval);
                return actions;
            }
        }
        actions.extend(self.send_turn(now, standard));
        actions
    }
}

impl ProfileBehavior {
    pub fn new(subscriptions: Subscriptions) -> Self {
        Self {
            profile: Profile::generic(),
            reported_channel: None,
            profile_locked: false,
            profile_mismatch: false,
            standard: StandardBehavior::default(),
            subscriptions,
            held: None,
            hud: HudState::default(),
            video_config: None,
            audio_config: None,
            bluetooth_music: false,
        }
    }

    /// Pre-select a profile using the host's last cached channel ID as a hint.
    /// Does not set `reported_channel`, so wire identification and auth checks
    /// continue to use only what the head unit actually reports.
    pub fn with_cached_channel(mut self, channel: Option<&str>) -> Self {
        let mut profile = resolve(channel);
        if let Some(configure) = &self.video_config {
            configure(&mut profile.video);
        }
        self.profile = profile;
        self.standard
            .set_video_recovery(self.profile.video.recovery);
        self
    }

    /// Apply host video settings after selecting the channel's [`Profile`].
    /// If `video.recovery` is set, `retry_interval` must be non-zero.
    pub fn with_video_config(
        mut self,
        configure: impl Fn(&mut VideoProfile) + Send + Sync + 'static,
    ) -> Self {
        configure(&mut self.profile.video);
        self.standard
            .set_video_recovery(self.profile.video.recovery);
        self.video_config = Some(Box::new(configure));
        self
    }

    /// The host routes music over Bluetooth for this connection.
    pub fn with_bluetooth_music(mut self) -> Self {
        self.bluetooth_music = true;
        self
    }

    /// Apply host settings to a fresh copy of the selected profile at each
    /// assistant turn or call start. Active turns and calls keep their settings.
    pub fn with_audio_config(
        mut self,
        configure: impl Fn(&mut AudioProfile) + Send + Sync + 'static,
    ) -> Self {
        self.audio_config = Some(Box::new(configure));
        self
    }

    /// Return the active profile with `with_video_config` applied.
    /// Dynamic `with_audio_config` overrides are evaluated per turn/call via `audio_profile()` and `explain()`.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// Format the active profile and each field's effective static/override layer.
    pub fn explain(&self) -> String {
        let mut effective = self.profile;
        effective.audio = self.audio_profile();
        explain_profile(self.reported_channel.as_deref(), &effective)
    }

    fn navi_active(&self) -> bool {
        self.hud.route.is_some() || (self.tts_requires_navi() && self.hud.tts_holds_navi)
    }

    fn on_channel_id(&mut self, channel: Option<&str>) {
        self.reported_channel = channel.map(str::to_owned);
        let mut profile = resolve(channel);
        if let Some(configure) = &self.video_config {
            configure(&mut profile.video);
        }
        if self.profile_locked {
            if profile != self.profile {
                self.profile_mismatch = true;
            }
            return;
        }
        if profile != self.profile {
            self.held = None;
            self.hud.clear_turn();
            self.profile = profile;
            self.standard.set_video_recovery(profile.video.recovery);
        }
    }

    fn reconcile_navi(&mut self, was_active: bool, emit_tts_init: bool) -> Vec<SessionAction> {
        let mut actions = Vec::new();
        let active = self.navi_active();
        if !was_active && active {
            actions.push(SessionAction::SetNaviModule(NavigationStatus::Running));
        } else if was_active && !active {
            self.hud.clear_route();
            actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
        }
        if emit_tts_init {
            actions.push(SessionAction::EmitTtsInit);
        }
        actions
    }

    fn on_hud_event(
        &mut self,
        now: Instant,
        config: Hud,
        event: SessionEvent,
    ) -> Vec<SessionAction> {
        use HostNavigation::*;
        use SessionEvent::*;
        match event {
            Host(TurnChanged(route, turn)) if matches!(turn.action, 1 | 2) => {
                self.hud
                    .update_turn(now, config, &mut self.standard, route, turn)
            }
            Host(TurnPending(route)) => {
                if self.hud.route == Some(route) {
                    self.hud.latest = None;
                    self.hud.due = None;
                }
                Vec::new()
            }
            Host(TurnHidden(_) | TurnChanged(..)) => {
                self.hud.clear_turn();
                self.standard.on_event(now, event)
            }
            TbtSubscription(active) => {
                let actions = self.standard.on_event(now, event);
                if !active {
                    self.hud.sent = None;
                    self.hud.due = None;
                } else if self.hud.sent.is_none() {
                    return self.hud.send_turn(now, &mut self.standard);
                }
                actions
            }
            Tick { .. } if self.hud.due.is_some_and(|at| at <= now) => {
                let mut actions = self.standard.on_event(now, event);
                actions.extend(self.hud.send_turn(now, &mut self.standard));
                actions
            }
            _ => self.standard.on_event(now, event),
        }
    }
}

impl SessionBehavior for ProfileBehavior {
    fn subscriptions(&self) -> Subscriptions {
        self.subscriptions
    }

    fn video_profile(&self) -> VideoProfile {
        self.profile.video
    }

    fn feature_configs(&mut self, configs: &[(String, i32)]) {
        // HeadSwap@8297ac0 AaBridge.kt hondaBtMusic protects the HU's Bluetooth source.
        // Here mode 1 stays latched for the session and only gates CarLife music.
        self.bluetooth_music |= configs
            .iter()
            .any(|(key, value)| key == "AUDIO_TRANSMISSION_MODE" && *value == 1);
    }

    fn carlife_music(&self) -> bool {
        !(self.profile.channel == Some(honda::CHANNEL_20772104) && self.bluetooth_music)
    }

    fn audio_profile(&self) -> AudioProfile {
        let mut audio = self.profile.audio;
        if let Some(configure) = &self.audio_config {
            configure(&mut audio);
        }
        audio
    }

    fn media_max_age(&self) -> Option<Duration> {
        self.profile.media_max_age
    }

    fn vr_running_reported(&mut self, now: Instant) {
        self.standard.vr_running_reported(now);
    }

    fn module_command(&self, control: ModuleControl) -> Option<Command> {
        self.standard.module_command(control)
    }

    fn accept_module_command(&mut self, now: Instant, command: Command) -> bool {
        self.standard.accept_module_command(now, command)
    }

    fn tts_requires_navi(&self) -> bool {
        self.profile.hud.is_some()
    }

    fn accept_input(&mut self, now: Instant, event: &InputEvent) -> bool {
        if matches!(event, InputEvent::Key(_)) {
            return self.standard.accept_input(now, event);
        }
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

    fn lock_profile(&mut self) {
        self.profile_locked = true;
    }

    fn take_profile_mismatch(&mut self) -> bool {
        std::mem::take(&mut self.profile_mismatch)
    }

    fn on_event(&mut self, now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        use HostNavigation::*;
        use SessionEvent::*;

        let was_active = self.navi_active();
        if let ChannelId(channel) = &event {
            self.on_channel_id(channel.as_deref());
            // Before Ready, reconcile an active prompt if identification swaps
            // between generic and a profile that requires NAVI.
            if !self.profile_locked {
                return self.reconcile_navi(was_active, false);
            }
            return Vec::new();
        }
        match &event {
            Host(RouteStarted(route)) => self.hud.set_route(Some(*route)),
            // A subscribed card can precede both RouteStarted and the HU ID.
            Host(TurnChanged(route, turn))
                if self.profile.hud.is_none()
                    && self.standard.tbt_active()
                    && matches!(turn.action, 1 | 2) =>
            {
                self.hud.set_route(Some(*route));
            }
            Host(RouteEnded(_) | SourceChanged) if self.hud.route.is_some() => {
                self.hud.clear_route();
                self.hud.tts_holds_navi = false;
                let road = if self.profile.hud.is_some() {
                    "目的地"
                } else {
                    ""
                };
                return self.standard.end_navigation(road);
            }
            // Track prompt eligibility independently of the current profile so
            // pre-Ready identification can still acquire NAVI for this prompt.
            TtsStarting => self.hud.tts_holds_navi = true,
            TtsEnded => self.hud.tts_holds_navi = false,
            _ => {}
        }
        let controls_navi = self.profile.hud.is_some();
        if matches!(event, TtsStarting | TtsEnded)
            || (controls_navi
                && matches!(event, Host(RouteStarted(_) | RouteEnded(_) | SourceChanged)))
        {
            return self.reconcile_navi(was_active, matches!(event, TtsStarting));
        }
        match self.profile.hud {
            Some(config) => self.on_hud_event(now, config, event),
            None => self.standard.on_event(now, event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openlife_md::TurnDetail;

    #[test]
    fn clear_route_preserves_tts_holds_navi() {
        let now = Instant::now();
        let mut hud = HudState {
            route: Some(RouteId(1)),
            tts_holds_navi: true,
            focus_nudged: true,
            latest: Some(NextTurn {
                action: 2,
                next_turn: 1,
                road_name: "Main St".into(),
                total_distance: 500,
                remaining_distance: 200,
                detail: TurnDetail::TimeSeconds(15),
            }),
            sent: Some((
                now,
                NextTurn {
                    action: 1,
                    next_turn: 1,
                    road_name: "Main St".into(),
                    total_distance: 500,
                    remaining_distance: 200,
                    detail: TurnDetail::TimeSeconds(15),
                },
            )),
            due: Some(now + Duration::from_secs(1)),
        };

        hud.clear_route();

        assert!(hud.tts_holds_navi);
        assert!(hud.route.is_none());
        assert!(!hud.focus_nudged);
        assert!(hud.latest.is_none());
        assert!(hud.sent.is_none());
        assert!(hud.due.is_none());
        assert!(hud.active());
    }
}

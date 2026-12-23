use crate::{explain_profile, honda, resolve, Hud, Profile, VideoProfile};
use openlife_md::{
    AudioProfile, CallMode, Command, HostNavigation, InputEvent, ModuleControl, NavigationStatus,
    NextTurn, Point, RouteId, SessionAction, SessionBehavior, SessionEvent, StandardBehavior,
    Subscriptions,
};
use std::time::{Duration, Instant};

/// Create one per connection in `Delegate::behavior`. The HU can query the
/// host's subscriptions before it reports its channel.
pub struct ProfileBehavior {
    profile: Profile,
    reported_channel: Option<String>,
    standard: StandardBehavior,
    subscriptions: Subscriptions,
    held: Option<(Point, Instant)>,
    hud: HudState,
    video_config: Option<Box<VideoConfig>>,
    audio_config: Option<Box<AudioConfig>>,
    call_navi: Option<bool>,
    bluetooth_music: bool,
}

type VideoConfig = dyn Fn(&mut VideoProfile) + Send + Sync;
type AudioConfig = dyn Fn(&mut AudioProfile) + Send + Sync;

const NAVI_REARM_DELAY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct HudState {
    route: Option<RouteId>,
    tts_holds_navi: bool,
    focus_nudged: bool,
    navi_raised_at: Option<Instant>,
    awaiting_subscribe: bool,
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
        if !self.tts_holds_navi {
            self.navi_raised_at = None;
            self.awaiting_subscribe = false;
        }
    }

    fn note_navi_raised(&mut self, now: Instant, tbt_active: bool) {
        self.navi_raised_at = Some(now);
        self.awaiting_subscribe = !tbt_active;
    }

    fn is_stale_raise(&self, now: Instant) -> bool {
        self.navi_raised_at
            .is_some_and(|at| now >= at + NAVI_REARM_DELAY)
            && self.sent.is_none()
    }

    fn send_turn(&mut self, now: Instant, standard: &mut StandardBehavior) -> Vec<SessionAction> {
        if self.latest.is_none() {
            return Vec::new();
        }
        let mut actions = Vec::new();
        // Honda Swift Session.nudgeNavigationFocus: reacquire focus once per
        // route before SHOW. A START echo must not trigger another nudge.
        if !self.focus_nudged {
            self.focus_nudged = true;
            if self.is_stale_raise(now) {
                actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
            }
            actions.push(SessionAction::SetNaviModule(NavigationStatus::Running));
            self.note_navi_raised(now, standard.tbt_active());
        }
        let latest = self.latest.as_ref().unwrap();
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
            self.note_navi_raised(now, standard.tbt_active());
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
            standard: StandardBehavior::default(),
            subscriptions,
            held: None,
            hud: HudState::default(),
            video_config: None,
            audio_config: None,
            call_navi: None,
            bluetooth_music: false,
        }
    }

    /// Apply host video settings after selecting the channel's [`Profile`].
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

    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// Format the active profile and each field's effective static/override layer.
    pub fn explain(&self) -> String {
        explain_profile(self.reported_channel.as_deref(), &self.profile)
    }

    fn navi_active(&self) -> bool {
        self.hud.route.is_some() || (self.tts_requires_navi() && self.hud.tts_holds_navi)
    }

    fn hud_rearm_deadline(&self) -> Option<Instant> {
        if self.profile.hud.is_some()
            && self.hud.route.is_some()
            && self.hud.latest.is_some()
            && !self.standard.tbt_active()
            && self.hud.awaiting_subscribe
        {
            self.hud.navi_raised_at.map(|at| at + NAVI_REARM_DELAY)
        } else {
            None
        }
    }
}

impl SessionBehavior for ProfileBehavior {
    fn subscriptions(&self) -> Subscriptions {
        self.subscriptions
    }

    fn fixed_video_size(&self) -> Option<openlife_md::machine::Size> {
        self.profile.video.fixed_size
    }

    fn video_pause_keepalive(&self) -> Option<Duration> {
        self.profile.video.pause_keepalive
    }

    fn recover_video_on_foreground(&self) -> bool {
        self.profile.video.recover_on_foreground
    }

    fn max_video_frame_bytes(&self) -> Option<usize> {
        self.profile.video.max_frame_bytes
    }

    fn video_queue_limits(&self) -> Option<crate::VideoQueueLimits> {
        self.profile.video.queue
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

    fn call_changed(&mut self, mode: Option<CallMode>) {
        // Pin only the Ch4 call's NAVI requirement. Other profile settings,
        // including real route guidance, still follow new channel reports.
        self.call_navi = mode
            .filter(|m| matches!(m, CallMode::DownlinkOnly | CallMode::TtsMic))
            .map(|_| self.profile.hud.is_some());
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
        self.call_navi.unwrap_or(self.profile.hud.is_some())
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
            .chain(self.hud_rearm_deadline())
            .min()
    }

    fn on_event(&mut self, now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        use HostNavigation::*;
        use SessionEvent::*;

        // Carry prompts across late identification so Ch4 can acquire NAVI
        // on a head unit that needs it.
        let was_active = self.navi_active();
        let was_hud = self.profile.hud.is_some();
        if let ChannelId(channel) = &event {
            self.reported_channel = channel.clone();
            let mut profile = resolve(channel.as_deref());
            if let Some(configure) = &self.video_config {
                configure(&mut profile.video);
            }
            if profile != self.profile {
                self.held = None;
                self.hud.clear_turn();
                if profile.hud.is_none() {
                    self.hud.navi_raised_at = None;
                    self.hud.awaiting_subscribe = false;
                }
                self.profile = profile;
                self.standard.set_video_recovery(profile.video.recovery);
            }
        }
        let mut actions = Vec::new();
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
                self.hud.tts_holds_navi = false;
                self.hud.clear_route();
                let road = if self.profile.hud.is_some() {
                    "目的地"
                } else {
                    ""
                };
                return self.standard.end_navigation(road);
            }
            TtsStarting => self.hud.tts_holds_navi = self.call_navi != Some(false),
            TtsEnded => self.hud.tts_holds_navi = false,
            _ => {}
        }
        let controls_navi = self.profile.hud.is_some() || self.call_navi == Some(true);
        if matches!(event, ChannelId(_) | TtsStarting | TtsEnded)
            || (controls_navi
                && matches!(event, Host(RouteStarted(_) | RouteEnded(_) | SourceChanged)))
        {
            let active = self.navi_active();
            if !was_active && active {
                actions.push(SessionAction::SetNaviModule(NavigationStatus::Running));
                if self.profile.hud.is_some() {
                    self.hud.note_navi_raised(now, self.standard.tbt_active());
                }
            } else if was_active && !active {
                self.hud.clear_route();
                self.hud.navi_raised_at = None;
                self.hud.awaiting_subscribe = false;
                actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
            } else if self.profile.hud.is_some() && active {
                if !was_hud {
                    self.hud.navi_raised_at.get_or_insert(now);
                    self.hud.awaiting_subscribe = !self.standard.tbt_active();
                } else if matches!(event, Host(RouteStarted(_))) && self.hud.is_stale_raise(now) {
                    actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
                    actions.push(SessionAction::SetNaviModule(NavigationStatus::Running));
                    self.hud.note_navi_raised(now, self.standard.tbt_active());
                }
            }
            if matches!(event, TtsStarting) {
                actions.push(SessionAction::EmitTtsInit);
            }
            return actions;
        }
        let Some(config) = self.profile.hud else {
            return self.standard.on_event(now, event);
        };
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
                } else {
                    self.hud.awaiting_subscribe = false;
                    if self.hud.sent.is_none() {
                        return self.hud.send_turn(now, &mut self.standard);
                    }
                }
                actions
            }
            Tick { .. } if self.hud.due.is_some_and(|at| at <= now) => {
                let mut actions = self.standard.on_event(now, event);
                actions.extend(self.hud.send_turn(now, &mut self.standard));
                actions
            }
            Tick { .. } if self.hud_rearm_deadline().is_some_and(|at| at <= now) => {
                let mut actions = self.standard.on_event(now, event);
                self.hud.navi_raised_at = Some(now);
                self.hud.awaiting_subscribe = false;
                actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
                actions.push(SessionAction::SetNaviModule(NavigationStatus::Running));
                actions
            }
            _ => self.standard.on_event(now, event),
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
            navi_raised_at: Some(now),
            awaiting_subscribe: false,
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
        assert_eq!(hud.navi_raised_at, Some(now));
        assert!(hud.latest.is_none());
        assert!(hud.sent.is_none());
        assert!(hud.due.is_none());
        assert!(hud.active());
    }
}

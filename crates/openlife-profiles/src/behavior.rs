use crate::{honda, resolve, Hud, Profile};
use openlife_md::{
    proto, AssistantCommand, AudioCommand, CallMode, Command, HostNavigation, InputEvent,
    ModuleControl, NavigationStatus, NextTurn, Point, RouteId, SessionAction, SessionBehavior,
    SessionEvent, StandardBehavior, Subscriptions, TurnDetail, VrStatus,
};
use std::time::{Duration, Instant};

/// Create one per connection in `Delegate::behavior`. The HU can query the
/// host's subscriptions before it reports its channel.
pub struct ProfileBehavior {
    profile: Profile,
    standard: StandardBehavior,
    subscriptions: Subscriptions,
    held: Option<(Point, Instant)>,
    hud: HudState,
    speech: Speech,
    call_navi: Option<bool>,
    last_vr_report: Option<Instant>,
    last_voice_key: Option<Instant>,
    bluetooth_music: bool,
}

// A late channel ID must not change the sequence halfway through a turn.
#[derive(Clone, Copy)]
enum Speech {
    Waiting,
    Standard,
    Listening,
    Replying,
}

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

    fn send_turn(&mut self, now: Instant, config: Hud) -> Vec<SessionAction> {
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
        self.due = Some(now + config.keepalive_interval);
        actions.push(SessionAction::SendNextTurn(turn));
        actions
    }

    fn update_turn(
        &mut self,
        now: Instant,
        config: Hud,
        subscribed: bool,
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
        if !subscribed {
            return actions;
        }
        if let (Some(previous), Some((at, sent))) = (previous, &self.sent) {
            let current = self.latest.as_ref().unwrap();
            let interval = if current == sent {
                config.keepalive_interval
            } else if previous.next_turn == current.next_turn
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
        actions.extend(self.send_turn(now, config));
        actions
    }
}

impl ProfileBehavior {
    pub fn new(subscriptions: Subscriptions) -> Self {
        Self {
            profile: Profile::generic(),
            standard: StandardBehavior::default(),
            subscriptions,
            held: None,
            hud: HudState::default(),
            speech: Speech::Waiting,
            call_navi: None,
            last_vr_report: None,
            last_voice_key: None,
            bluetooth_music: false,
        }
    }

    /// The host routes music over Bluetooth for this connection.
    pub fn with_bluetooth_music(mut self) -> Self {
        self.bluetooth_music = true;
        self
    }

    pub fn profile(&self) -> Profile {
        self.profile
    }

    fn navi_active(&self) -> bool {
        self.hud.route.is_some() || (self.tts_requires_navi() && self.hud.tts_holds_navi)
    }

    fn accept_voice_key(&mut self, now: Instant) -> bool {
        // HeadSwap@8297ac0 AaBridge.VOICE_KEY_DEBOUNCE_MS covers both Ch1 and Ch6.
        if self
            .last_voice_key
            .is_some_and(|at| now < at + Duration::from_millis(500))
        {
            return false;
        }
        self.last_voice_key = Some(now);
        true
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

    fn assistant_mode(&self) -> crate::AssistantMode {
        self.profile.assistant_mode
    }

    fn call_mode(&self) -> CallMode {
        self.profile.call_mode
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
        self.last_vr_report = Some(now);
    }

    fn module_command(&self, control: ModuleControl) -> Option<Command> {
        (self.profile.siri_half_duplex
            && control.module == proto::VR_MODULE
            && control.state == proto::VR_RUNNING)
            .then_some(Command::Siri)
    }

    fn accept_module_command(&mut self, now: Instant, command: Command) -> bool {
        if !self.profile.siri_half_duplex || command != Command::Siri {
            return true;
        }
        // HeadSwap CarLifeSession.VR_ECHO_MS suppresses reflected VR=1 before key debounce.
        self.last_vr_report
            .is_none_or(|at| now >= at + Duration::from_millis(1500))
            && self.accept_voice_key(now)
    }

    fn assistant(&mut self, command: AssistantCommand) -> Vec<AudioCommand> {
        use AssistantCommand::*;
        use AudioCommand::*;
        use Speech::*;
        use VrStatus::*;

        let running = ReportVrModule(Running);
        let idle = ReportVrModule(Idle);
        let init = VrInit {
            rate: 16_000,
            channels: 1,
        };
        let (next, writes) = match (self.speech, command) {
            (Waiting, intent @ (Listen | Reply)) if !self.profile.siri_half_duplex => {
                (Standard, self.standard.assistant(intent))
            }
            (Standard, End) => (Waiting, self.standard.assistant(End)),
            (Standard, intent) => (Standard, self.standard.assistant(intent)),
            // Carlife_on_box@d9397d90 NativeServiceState.applicationMicrophone raises VR before capture.
            (Waiting, Listen) => (Listening, vec![running, MicStart]),
            (Replying, Listen) => (Listening, vec![VrStop, idle, running, MicStart]),
            // Locally close possible implicit capture even on a direct reply.
            (Waiting, Reply) => (Replying, vec![running, MicEnd, init]),
            (Listening, Reply) => (Replying, vec![MicEnd, init]),
            (Replying, Data { timestamp_ms, data }) => {
                (Replying, vec![VrData { timestamp_ms, data }])
            }
            (Listening, End) => (Waiting, vec![MicEnd, idle]),
            (Replying, End) => (Waiting, vec![VrStop, idle]),
            _ => return Vec::new(),
        };
        self.speech = next;
        writes
    }

    fn tts_requires_navi(&self) -> bool {
        self.call_navi.unwrap_or(self.profile.hud.is_some())
    }

    fn accept_input(&mut self, now: Instant, event: &InputEvent) -> bool {
        if self.profile.siri_half_duplex && event.voice_key() == Some(true) {
            return self.accept_voice_key(now);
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
        use HostNavigation::*;
        use SessionEvent::*;

        // Carry prompts across late identification so Ch4 can acquire NAVI
        // on a head unit that needs it.
        let was_active = self.navi_active();
        if let ChannelId(channel) = &event {
            let profile = resolve(channel.as_deref());
            if profile != self.profile {
                self.held = None;
                self.last_voice_key = None;
                self.hud.clear_turn();
                self.profile = profile;
                self.standard.set_video_recovery(profile.video.recovery);
            }
        }
        let mut actions = Vec::new();
        match &event {
            Host(RouteStarted(route)) => self.hud.set_route(Some(*route)),
            Host(RouteEnded(_) | SourceChanged)
                if self.profile.hud.is_some() && self.hud.route.is_some() =>
            {
                // Honda Swift Session.announceNavigationStopped hides before STOP.
                // Ch4 can finish independently and must not send IDLE afterwards.
                if self.hud.sent.is_some() && self.standard.tbt_active() {
                    actions.push(SessionAction::SendNextTurn(NextTurn {
                        action: 3,
                        next_turn: 24,
                        road_name: "目的地".into(),
                        total_distance: 0,
                        remaining_distance: 0,
                        detail: TurnDetail::TimeSeconds(0),
                    }));
                }
                self.hud.clear_route();
                self.hud.tts_holds_navi = false;
                actions.push(SessionAction::SetNaviModule(NavigationStatus::Stopped));
                return actions;
            }
            Host(RouteEnded(_) | SourceChanged) => self.hud.set_route(None),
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
            } else if was_active && !active {
                self.hud.clear_route();
                actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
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
                    .update_turn(now, config, self.standard.tbt_active(), route, turn)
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
                    return self.hud.send_turn(now, config);
                }
                actions
            }
            Tick { .. } if self.hud.due.is_some_and(|at| at <= now) => {
                let mut actions = self.standard.on_event(now, event);
                actions.extend(self.hud.send_turn(now, config));
                actions
            }
            _ => self.standard.on_event(now, event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

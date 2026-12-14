use crate::{honda, resolve, Hud, Profile};
use openlife_md::{
    proto, AssistantCommand, AudioCommand, Command, HostNavigation, InputEvent, ModuleControl,
    NavigationStatus, NextTurn, Point, RouteId, SessionAction, SessionBehavior, SessionEvent,
    StandardBehavior, Subscriptions, TurnDetail, VrStatus,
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
    tts: bool,
    // HeadSwap@8297ac0 AaBridge.rearmNavi reuses a fresh NAVI=1 only before its first SHOW.
    unused_raise: Option<Instant>,
    waiting_start: bool,
    latest: Option<NextTurn>,
    sent: Option<(Instant, NextTurn)>,
    last_show: Option<Instant>,
    due: Option<Instant>,
}

impl HudState {
    fn active(&self) -> bool {
        self.route.is_some() || self.tts
    }

    fn record_raise(&mut self, now: Instant) {
        self.unused_raise = Some(now);
        self.waiting_start = true;
    }

    fn raise(&mut self, now: Instant) -> SessionAction {
        self.record_raise(now);
        SessionAction::SetNaviModule(NavigationStatus::Running)
    }

    fn set_route(&mut self, route: Option<RouteId>) {
        if self.route != route {
            self.clear_turn();
            self.route = route;
        }
    }

    fn clear_turn(&mut self) {
        self.latest = None;
        self.sent = None;
        self.last_show = None;
        self.due = None;
    }

    fn send_turn(&mut self, now: Instant, force_show: bool) -> Vec<SessionAction> {
        self.due = None;
        self.waiting_start = false;
        let Some(mut turn) = self.latest.clone() else {
            return Vec::new();
        };
        if force_show {
            turn.action = 1;
        }
        if turn.action == 1 {
            self.last_show = Some(now);
            self.unused_raise = None;
        }
        self.sent = Some((now, turn.clone()));
        turn.road_name = honda::cluster_road(&turn.road_name, turn.next_turn);
        vec![SessionAction::SendNextTurn(turn)]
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
        // HeadSwap AaMeta.NEW_TURN_JUMP_M treats a 40 m increase as a new maneuver.
        let same = self.latest.as_ref().is_some_and(|last| {
            last.next_turn == turn.next_turn
                && last.road_name == turn.road_name
                && turn
                    .remaining_distance
                    .saturating_sub(last.remaining_distance)
                    < 40
        });
        let update = same && turn.action == 2;
        if !same
            || self
                .last_show
                .is_some_and(|at| now >= at + config.rearm_after)
        {
            turn.action = 1;
        }
        self.latest = Some(turn);
        let mut actions = Vec::new();
        if !was_active {
            actions.push(self.raise(now));
        }
        if !subscribed {
            return actions;
        }
        if self.waiting_start {
            let due = self.unused_raise.unwrap() + config.resubscribe_timeout;
            if now < due {
                self.due = Some(due);
                return actions;
            }
        }
        if let Some((sent, last)) = self
            .sent
            .as_ref()
            .filter(|(at, _)| now < *at + config.rearm_after)
        {
            // AaMeta.NAVI_KEEPALIVE_MS allows an unchanged turn through every five seconds.
            if self.latest.as_ref() == Some(last) && now < *sent + Duration::from_secs(5) {
                self.due = None;
                return Vec::new();
            }
            if update && now < *sent + config.update_interval {
                self.due = Some(*sent + config.update_interval);
                return Vec::new();
            }
            return self.send_turn(now, false);
        }
        // AaBridge.NAVI_REARM_FRESH_MS avoids toggling NAVI twice before the first SHOW.
        if self
            .unused_raise
            .is_some_and(|at| now < at + Duration::from_secs(5))
        {
            return self.send_turn(now, true);
        }
        self.due = Some(now + config.resubscribe_timeout);
        vec![
            SessionAction::SetNaviModule(NavigationStatus::Idle),
            self.raise(now),
        ]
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
        self.profile.hud.is_some()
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

        // HeadSwap@8297ac0 AaBridge.routeNavi / releaseTtsNavi share NAVI between route
        // and prompt. Locally we carry both across identification and wait for the NAVI
        // write before Ch4 INIT instead of using the upstream fixed delay.
        let was_active = self.hud.route.is_some() || (self.profile.hud.is_some() && self.hud.tts);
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
            Host(RouteEnded(_) | SourceChanged) => {
                // HeadSwap@8297ac0 AaMeta.endRoute clears the arrow even while TTS holds NAVI.
                if self.profile.hud.is_some()
                    && self.hud.sent.is_some()
                    && self.standard.tbt_active()
                {
                    actions.push(SessionAction::SendNextTurn(NextTurn {
                        action: 3,
                        next_turn: 24,
                        road_name: "目的地".into(),
                        total_distance: 0,
                        remaining_distance: 0,
                        detail: TurnDetail::TimeSeconds(0),
                    }));
                }
                self.hud.set_route(None);
            }
            TtsStarting => self.hud.tts = true,
            TtsEnded => self.hud.tts = false,
            _ => {}
        }
        let Some(config) = self.profile.hud else {
            match &event {
                ChannelId(_) if was_active && self.hud.route.is_none() => {
                    return vec![SessionAction::SetNaviModule(NavigationStatus::Idle)];
                }
                Host(RouteStarted(_)) => self.hud.record_raise(now),
                TbtSubscription(true) => self.hud.waiting_start = false,
                Host(TurnChanged(_, turn)) if turn.action == 1 && self.standard.tbt_active() => {
                    self.hud.waiting_start = false;
                    self.hud.unused_raise = None;
                }
                _ => {}
            }
            return self.standard.on_event(now, event);
        };
        match event {
            Host(TurnChanged(route, turn)) if matches!(turn.action, 1 | 2) => {
                return self
                    .hud
                    .update_turn(now, config, self.standard.tbt_active(), route, turn);
            }
            Host(TurnHidden(_) | TurnChanged(..)) => {
                self.hud.clear_turn();
                return self.standard.on_event(now, event);
            }
            TbtSubscription(active) => {
                let actions = self.standard.on_event(now, event);
                if active {
                    return self.hud.send_turn(now, true);
                }
                self.hud.due = None;
                return actions;
            }
            Tick { .. } if self.hud.due.is_some_and(|at| at <= now) => {
                let mut actions = self.standard.on_event(now, event);
                actions.extend(self.hud.send_turn(now, self.hud.waiting_start));
                return actions;
            }
            Host(_) | ChannelId(_) | TtsStarting | TtsEnded => {}
            _ => return self.standard.on_event(now, event),
        }
        if !was_active && self.hud.active() {
            actions.push(self.hud.raise(now));
        } else if was_active && !self.hud.active() {
            self.hud = HudState::default();
            actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
        }
        if matches!(event, TtsStarting) {
            actions.push(SessionAction::EmitTtsInit);
        }
        actions
    }
}

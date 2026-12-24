//! Per-connection control. The session owns the behavior and executes its
//! actions in order on the same writer that received the event.
use super::handshake::{HandshakeEvent, HandshakeStep};
use super::video::{Keyframes, VideoRecovery};
use super::voice::AssistantCommand;
use crate::{
    link::Subscriptions, proto, Command, InputEvent, ModuleControl, NextTurn, Track, TurnDetail,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RouteId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostNavigation {
    RouteStarted(RouteId),
    TurnChanged(RouteId, NextTurn),
    /// The next maneuver is incomplete. Keep the current display but stop
    /// refreshing or replaying its contents until the host supplies a turn.
    TurnPending(RouteId),
    TurnHidden(RouteId),
    RouteEnded(RouteId),
    SourceChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationStatus {
    Idle,
    Running,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoderState {
    Started,
    Paused,
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyframeReason {
    EncoderStart,
    EncoderReset,
    FrameTooLarge,
    QueueDrop,
    TransportBackpressure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    ChannelId(Option<String>),
    /// The initial module list has been sent. Host navigation starts here.
    Ready,
    /// Each accepted turn-by-turn START or STOP, including repeats.
    TbtSubscription(bool),
    VideoEncoder(VideoEncoderState),
    /// Initial screen state followed by updates from the outlet.
    VideoStream(bool),
    /// A local keyframe write covering the latest queue loss completed.
    /// This is not a decoder ACK.
    VideoIdrSent,
    VideoKeyframeDemand(KeyframeReason),
    /// Hold the first prompt frame or the Ch4 call until EmitTtsInit.
    TtsStarting,
    /// The local write of NAVI_TTS_END completed.
    TtsEnded,
    Host(HostNavigation),
    Tick {
        video_queue_empty: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAction {
    /// Wait for the local Ch1 write before executing the next action.
    SetNaviModule(NavigationStatus),
    /// Sent only while turn-by-turn data is subscribed.
    SendNextTurn(NextTurn),
    RequestKeyframe,
    EmitTtsInit,
    ResendNowPlaying,
}

/// All callbacks run synchronously in the writer loop. Do not block or wait
/// for a command. Use the supplied monotonic clock for absolute deadlines.
/// The default event hook opens Ch4 immediately. Forward unhandled events to a
/// per-connection [StandardBehavior] to retain standard navigation, video
/// and prompt handling. A behavior delaying Ch4 must eventually return
/// [SessionAction::EmitTtsInit] or the prompt feed will remain paused.
pub trait SessionBehavior: Send {
    /// Choose the opening sequence before a channel ID is necessarily available.
    /// Authentication challenges always use the session's advertised identity.
    fn handshake(&mut self, event: HandshakeEvent<'_>) -> Vec<HandshakeStep> {
        event.standard()
    }

    fn subscriptions(&self) -> Subscriptions {
        Subscriptions::default()
    }

    /// Queue Ch4 INIT behind any pending NAVI module write.
    fn tts_requires_navi(&self) -> bool {
        false
    }

    /// Filter commands sent to Input. The delegate still observes the raw event.
    fn accept_input(&mut self, _now: Instant, _event: &crate::InputEvent) -> bool {
        true
    }

    /// Map additional module controls to input. The delegate still sees the raw control.
    fn module_command(&self, _control: crate::ModuleControl) -> Option<crate::Command> {
        None
    }

    /// Filter mapped module commands independently from physical input.
    fn accept_module_command(&mut self, _now: Instant, _command: crate::Command) -> bool {
        true
    }

    /// Restore idle VR once and send `VR_AUDIO_INTERRUPT` on hangup if audio is free.
    fn interrupt_vr_on_call_end(&self) -> bool {
        false
    }

    /// Treat `KEY_VR_STOP` as a Siri wake key instead of a release-only event.
    fn wake_on_vr_stop(&self) -> bool {
        false
    }

    /// The local write of a standalone VR_RUNNING report completed.
    fn vr_running_reported(&mut self, _now: Instant) {}

    /// HU feature lists may arrive before the channel ID and may be repeated.
    fn feature_configs(&mut self, _configs: &[(String, i32)]) {}

    /// When disabled, keep MUSIC idle and Ch3 silent. Metadata is independent.
    fn carlife_music(&self) -> bool {
        true
    }

    /// Maximum time a music PCM packet may wait before dispatch. Format and Ended never expire.
    fn media_max_age(&self) -> Option<Duration> {
        None
    }

    /// Read once at the beginning of an assistant turn or a call.
    fn audio_profile(&self) -> crate::AudioProfile {
        crate::AudioProfile::default()
    }

    /// Snapshot any call-specific behavior on admission and clear it after release.
    fn call_changed(&mut self, _mode: Option<crate::CallMode>) {}

    /// Override the first INIT size independently of the frame rate.
    fn fixed_video_size(&self) -> Option<crate::machine::Size> {
        None
    }

    /// Interval between empty VIDEO_DATA messages while paused on v2 or later.
    fn video_pause_keepalive(&self) -> Option<Duration> {
        None
    }

    fn recover_video_on_foreground(&self) -> bool {
        false
    }

    /// Maximum VIDEO_DATA access unit size, excluding protocol headers.
    fn max_video_frame_bytes(&self) -> Option<usize> {
        None
    }

    /// Limit the unsent video chain and wait for an IDR after loss.
    /// Sampled at connection and after each channel identification.
    fn video_queue_limits(&self) -> Option<crate::VideoQueueLimits> {
        None
    }

    /// Whether `filter_media` inspects or modifies outgoing track/artwork.
    fn filters_media(&self) -> bool {
        false
    }

    /// Only the outgoing copy is mutable. The original is retained for replay.
    fn filter_media(&mut self, _track: &mut Track, _art: &mut Option<Vec<u8>>) {}

    fn on_event(&mut self, _now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        match event {
            SessionEvent::TtsStarting => vec![SessionAction::EmitTtsInit],
            _ => Vec::new(),
        }
    }

    /// Return a new deadline or None after consuming a Tick.
    fn next_deadline(&self) -> Option<Instant> {
        None
    }
}

#[derive(Default)]
pub struct StandardBehavior {
    keyframes: Keyframes,
    tbt_active: bool,
    turn_visible: bool,
    last_vr_report: Option<Instant>,
    last_voice_key: Option<Instant>,
}

impl StandardBehavior {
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

    pub fn tbt_active(&self) -> bool {
        self.tbt_active
    }

    /// Record a card sent under an active TBT subscription.
    pub fn send_turn(&mut self, turn: NextTurn) -> SessionAction {
        self.turn_visible = matches!(turn.action, 1 | 2);
        SessionAction::SendNextTurn(turn)
    }

    fn hide_turn(&mut self, road_name: &str) -> SessionAction {
        self.send_turn(NextTurn {
            action: 3,
            next_turn: 24,
            road_name: road_name.into(),
            total_distance: 0,
            remaining_distance: 0,
            detail: TurnDetail::TimeSeconds(0),
        })
    }

    /// Withdraw a displayed card before releasing NAVI. Ch4 ends independently.
    pub fn end_navigation(&mut self, road_name: &str) -> Vec<SessionAction> {
        let mut actions = Vec::new();
        if self.turn_visible {
            actions.push(self.hide_turn(road_name));
        }
        actions.push(SessionAction::SetNaviModule(NavigationStatus::Idle));
        actions
    }

    pub fn set_video_recovery(&mut self, recovery: Option<VideoRecovery>) {
        self.keyframes.configure(recovery);
    }
}

impl SessionBehavior for StandardBehavior {
    fn vr_running_reported(&mut self, now: Instant) {
        self.last_vr_report = Some(now);
    }

    fn module_command(&self, control: ModuleControl) -> Option<Command> {
        (control.module == proto::VR_MODULE && control.state == proto::VR_RUNNING)
            .then_some(Command::Siri)
    }

    fn accept_module_command(&mut self, now: Instant, command: Command) -> bool {
        if command != Command::Siri {
            return true;
        }
        // HeadSwap CarLifeSession.VR_ECHO_MS suppresses reflected VR=1 before key debounce.
        self.last_vr_report
            .is_none_or(|at| now >= at + Duration::from_millis(1500))
            && self.accept_voice_key(now)
    }

    fn accept_input(&mut self, now: Instant, event: &InputEvent) -> bool {
        event.voice_key() != Some(true) || self.accept_voice_key(now)
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.keyframes.next_deadline()
    }

    fn on_event(&mut self, now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        use HostNavigation::*;
        use SessionAction::*;
        match event {
            SessionEvent::TtsStarting => return vec![EmitTtsInit],
            SessionEvent::TbtSubscription(active) => {
                self.tbt_active = active;
                if !active {
                    self.turn_visible = false;
                }
            }
            SessionEvent::Host(command) => match command {
                RouteStarted(_) => return vec![SetNaviModule(NavigationStatus::Running)],
                RouteEnded(_) | SourceChanged => return self.end_navigation(""),
                TurnChanged(_, turn) if self.tbt_active => return vec![self.send_turn(turn)],
                TurnHidden(_) if self.tbt_active => return vec![self.hide_turn("")],
                _ => {}
            },
            _ => return self.keyframes.on_event(now, event),
        }
        Vec::new()
    }
}

/// System phone state, independent of whether call audio uses CarLife or Bluetooth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PhoneState {
    /// A call is active on the current phone.
    Active,
    /// Only a transition from Active can trigger profile-specific VR recovery.
    Idle,
    /// Forget a departing phone and its pending recovery without reporting a hangup.
    #[default]
    Reset,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HostCommand {
    Navigation(HostNavigation),
    /// A non-muted call owns audio until End has been written. Use one producer
    /// for the call and resume ordinary feeds after Delegate::call_changed(None).
    Call(crate::CallCommand),
    /// Report phone state even when no call PCM reaches this session.
    PhoneState(PhoneState),
    /// Standalone capture, independent of ordinary navigation prompts.
    Microphone(bool),
    /// An explicit turn owns speech playback and capture until End or call takeover.
    Assistant(AssistantCommand),
}

/// One bounded FIFO per connection. Success means queued, not written.
/// Commands wait for MD_INFO. Navigation, call and assistant commands also hold
/// the FIFO until the initial module list has been sent.
#[derive(Debug, Clone)]
pub struct SessionHandle {
    tx: mpsc::Sender<HostCommand>,
    pub(super) owner: Arc<tokio::sync::RwLock<()>>,
    pub(super) acquire: mpsc::Sender<super::native::Request>,
    navi: Arc<Mutex<super::NaviLane>>,
}

impl SessionHandle {
    pub(super) fn channel(
        navi: Arc<Mutex<super::NaviLane>>,
        acquire: mpsc::Sender<super::native::Request>,
    ) -> (Self, mpsc::Receiver<HostCommand>) {
        let (tx, rx) = mpsc::channel(8);
        (
            Self {
                tx,
                navi,
                acquire,
                owner: Arc::default(),
            },
            rx,
        )
    }

    // A Start waiting behind a module write must precede navigation on the
    // other feed. Finish is the producer-side boundary for the next prompt.
    fn enqueue(&self, permit: mpsc::Permit<'_, HostCommand>, command: HostCommand) {
        use AssistantCommand::*;
        if let HostCommand::Assistant(cmd @ (Start { .. } | Finish | End)) = &command {
            let mut lane = self.navi.lock().unwrap();
            if matches!(cmd, Start { .. }) {
                lane.pending_starts += 1;
                lane.discard_on_finish = true;
            } else if std::mem::take(&mut lane.discard_on_finish) && *cmd == Finish {
                lane.discard();
            }
            permit.send(command);
            return;
        }
        permit.send(command);
    }

    pub async fn send(
        &self,
        command: HostCommand,
    ) -> Result<(), mpsc::error::SendError<HostCommand>> {
        let Ok(permit) = self.tx.reserve().await else {
            return Err(mpsc::error::SendError(command));
        };
        let Ok(_owner) = self.owner.try_read() else {
            return Err(mpsc::error::SendError(command));
        };
        self.enqueue(permit, command);
        Ok(())
    }

    pub fn try_send(
        &self,
        command: HostCommand,
    ) -> Result<(), mpsc::error::TrySendError<HostCommand>> {
        use mpsc::error::TrySendError::*;
        let Ok(_owner) = self.owner.try_read() else {
            return Err(Full(command));
        };
        match self.tx.try_reserve() {
            Ok(permit) => {
                self.enqueue(permit, command);
                Ok(())
            }
            Err(Full(())) => Err(Full(command)),
            Err(Closed(())) => Err(Closed(command)),
        }
    }

    /// All outlet feeds owned by this session have been returned, including
    /// on cancellation or EOF before the handshake. A new connection may start.
    pub async fn closed(&self) {
        self.tx.closed().await;
    }
}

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
    /// Open the first prompt frame or Ch4 call after any NAVI write ordered by
    /// `TtsStarting` (never deferred behind an arbitrary timer).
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
/// On [SessionEvent::TtsStarting], Ch4 opens immediately after any
/// [SessionAction::SetNaviModule] returned by the behavior (or already in
/// flight when `tts_requires_navi()` is true); behaviors cannot indefinitely
/// defer [SessionAction::EmitTtsInit]. Forward unhandled events to a
/// per-connection [StandardBehavior] to retain standard navigation, video
/// and prompt handling.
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

    /// Video sizing, pause keepalive, foreground recovery, frame cap and queue limits.
    /// `fixed_size` overrides the first INIT independently of frame rate;
    /// `queue` is sampled at connection, on pre-`Ready` channel identification, and
    /// once when locking the profile at `Ready`.
    /// `recovery` is not read by `Session` from this method; configure keyframe recovery
    /// via `StandardBehavior::set_video_recovery` (or `ProfileBehavior`).
    fn video_profile(&self) -> crate::VideoProfile {
        crate::VideoProfile::default()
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

    /// Called once as the session leaves handshake and enters `Ready`.
    /// After this point, profile settings stay fixed for the connection.
    fn lock_profile(&mut self) {}

    /// Return `true` if a `ChannelId` reported after `lock_profile()` resolves
    /// to a different profile and the host should reconnect cleanly.
    fn take_profile_mismatch(&mut self) -> bool {
        false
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

#[derive(Debug, PartialEq, Eq)]
pub enum HostCommand {
    Navigation(HostNavigation),
    /// A non-muted call owns audio until End has been written. Use one producer
    /// for the call and resume ordinary feeds after Delegate::call_changed(None).
    Call(crate::CallCommand),
    /// Report whether a system phone call is active, even when call audio stays on Bluetooth HFP.
    /// Active calls block native session acquisition.
    PhoneActive(bool),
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

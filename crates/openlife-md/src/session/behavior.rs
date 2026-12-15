//! Per-connection control. The session owns the behavior and executes its
//! actions in order on the same writer that received the event.
use super::handshake::{HandshakeEvent, HandshakeStep};
use super::video::{Keyframes, VideoRecovery};
use super::voice::{AssistantCommand, AudioCommand, VrStatus};
use crate::{link::Subscriptions, NextTurn, Track, TurnDetail};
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

    /// A standalone VR_RUNNING report was submitted on the command channel.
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

    /// Audio route for the next call.
    fn call_mode(&self) -> crate::CallMode {
        crate::CallMode::default()
    }

    /// Snapshot any call-specific behavior on admission and clear it after release.
    fn call_changed(&mut self, _mode: Option<crate::CallMode>) {}

    /// Selected once per explicit turn unless the host overrides it.
    fn assistant_mode(&self) -> crate::AssistantMode {
        crate::AssistantMode::default()
    }

    /// Expand one assistant intent into ordered, individually confirmed writes.
    fn assistant(&mut self, _command: AssistantCommand) -> Vec<AudioCommand> {
        Vec::new()
    }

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
    speech: AssistantPhase,
}

#[derive(Default, PartialEq, Eq)]
enum AssistantPhase {
    #[default]
    Waiting,
    Listening,
    Replying,
}

impl StandardBehavior {
    pub fn tbt_active(&self) -> bool {
        self.tbt_active
    }

    pub fn set_video_recovery(&mut self, recovery: Option<VideoRecovery>) {
        self.keyframes.configure(recovery);
    }
}

impl SessionBehavior for StandardBehavior {
    fn assistant(&mut self, command: AssistantCommand) -> Vec<AudioCommand> {
        use AssistantCommand::*;
        use AudioCommand::*;
        use VrStatus::*;

        match command {
            Listen if self.speech != AssistantPhase::Listening => {
                let writes = if self.speech == AssistantPhase::Replying {
                    vec![VrStop, MicStart]
                } else {
                    vec![ReportVrModule(Running), MicStart]
                };
                self.speech = AssistantPhase::Listening;
                writes
            }
            Reply if self.speech != AssistantPhase::Replying => {
                let mut writes = if self.speech == AssistantPhase::Listening {
                    vec![MicEnd]
                } else {
                    vec![ReportVrModule(Running)]
                };
                writes.push(VrInit {
                    rate: 16_000,
                    channels: 1,
                });
                self.speech = AssistantPhase::Replying;
                writes
            }
            Data { timestamp_ms, data } if self.speech == AssistantPhase::Replying => {
                vec![VrData { timestamp_ms, data }]
            }
            End => {
                let writes = match self.speech {
                    AssistantPhase::Listening => vec![MicEnd, ReportVrModule(Idle)],
                    AssistantPhase::Replying => vec![VrStop, ReportVrModule(Idle)],
                    AssistantPhase::Waiting => Vec::new(),
                };
                self.speech = AssistantPhase::Waiting;
                writes
            }
            _ => Vec::new(),
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.keyframes.next_deadline()
    }

    fn on_event(&mut self, now: Instant, event: SessionEvent) -> Vec<SessionAction> {
        use HostNavigation::*;
        use SessionAction::*;
        match event {
            SessionEvent::TtsStarting => return vec![EmitTtsInit],
            SessionEvent::TbtSubscription(active) => self.tbt_active = active,
            SessionEvent::Host(command) => match command {
                RouteStarted(_) => return vec![SetNaviModule(NavigationStatus::Running)],
                RouteEnded(_) | SourceChanged => {
                    return vec![SetNaviModule(NavigationStatus::Idle)]
                }
                TurnChanged(_, turn) if self.tbt_active => return vec![SendNextTurn(turn)],
                TurnHidden(_) if self.tbt_active => {
                    return vec![SendNextTurn(NextTurn {
                        action: 3,
                        next_turn: 0x18,
                        road_name: String::new(),
                        total_distance: 0,
                        remaining_distance: 0,
                        detail: TurnDetail::TimeSeconds(0),
                    })]
                }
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
    /// Standalone capture, independent of ordinary navigation prompts.
    Microphone(bool),
    /// An explicit turn owns speech playback and capture until End or call takeover.
    Assistant(AssistantCommand),
}

/// One bounded FIFO per connection. Success means queued, not written.
/// Commands wait for MD_INFO. Navigation, call and assistant commands also hold
/// the FIFO until the initial module list has been sent.
#[derive(Debug, Clone)]
pub struct SessionHandle(mpsc::Sender<HostCommand>);

impl SessionHandle {
    pub(super) fn channel() -> (Self, mpsc::Receiver<HostCommand>) {
        let (tx, rx) = mpsc::channel(8);
        (Self(tx), rx)
    }

    pub async fn send(
        &self,
        command: HostCommand,
    ) -> Result<(), mpsc::error::SendError<HostCommand>> {
        self.0.send(command).await
    }

    pub fn try_send(
        &self,
        command: HostCommand,
    ) -> Result<(), mpsc::error::TrySendError<HostCommand>> {
        self.0.try_send(command)
    }

    /// All outlet feeds owned by this session have been returned, including
    /// on cancellation or EOF before the handshake. A new connection may start.
    pub async fn closed(&self) {
        self.0.closed().await;
    }
}

//! One audio owner per connection. Commands plan a bounded batch of steps;
//! only the session drives it, one local write confirmation at a time.
use super::assistant::{AssistantState, Turn};
use super::behavior::{HostCommand, PhoneState, SessionEvent};
use super::call::{Call, CallCommand, CallMode};
use super::voice::{AssistantCommand, MicOwner, VrStatus};
use super::{Prompt, Session, ASSISTANT_TTS_IDLE, TTS_HOLD};
use crate::{proto, service::*};
use anyhow::Result;
use openlife_proto::transport::Sender;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::{sync::mpsc, time::Instant};

use AudioStep::*;
use VrStatus::{Idle, Running};

const VR_HOLD: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) enum AudioState {
    #[default]
    Idle,
    Recording,
    Assistant(Turn),
    Call(Call),
}

// Phone state can arrive before or after the last telephony PCM.
#[derive(Default)]
enum Phone {
    #[default]
    Idle,
    Active,
    Draining,
    RepeatAt(Instant),
}

#[derive(Default)]
pub(super) struct Audio {
    phone: Phone,
    pub state: AudioState,
    // A muted call has no claim on the player or recorder.
    muted_call: bool,
    pub queue: VecDeque<AudioStep>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AudioStep {
    /// Enable [crate::link::Voice::mic] after MIC_RECOG_START is written.
    MicStart,
    /// Disable microphone delivery with MIC_RECORD_END.
    MicEnd,
    /// Write VR_MODULE_STATUS first, then MODULE_STATUS.
    SetVrModule(VrStatus),
    /// Report MODULE_STATUS on Ch1 alone.
    ReportVrModule(VrStatus),
    /// Announce a playback format without changing the microphone or module.
    VrInit {
        rate: u32,
        channels: u16,
    },
    /// Signed little-endian 16-bit PCM in the announced format.
    VrData {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    /// Stop playback only.
    VrStop,
    VrInterrupt,
    HoldVr,
    RepeatIdleLater,
    MediaInit,
    MediaStop,
    MusicIdle,
    MediaData {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    TtsInit,
    WriteTtsInit {
        rate: u32,
        channels: u16,
    },
    TtsData {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    TtsEnd,
    HoldTts {
        tail_rate: Option<u32>,
    },
    DiscardNavi,
    AssistantPcmWritten,
    PromptEnded,
    WaitNavi,
    Recording(bool),
    VrReported(i32),
    VoiceReleased,
    AssistantChanged(Option<AssistantState>),
    CallChanged(Option<CallMode>),
    WaitMedia,
}

impl Audio {
    fn cancel_repeat(&mut self) {
        if matches!(self.phone, Phone::RepeatAt(_)) {
            self.phone = Phone::Idle;
        }
    }

    pub fn call_active(&self) -> bool {
        self.muted_call || self.in_call() || matches!(self.phone, Phone::Active)
    }

    pub fn in_call(&self) -> bool {
        matches!(self.state, AudioState::Call(_))
    }

    pub fn permits_navi(&self) -> bool {
        matches!(self.state, AudioState::Idle | AudioState::Recording)
    }

    pub fn finishing(&self) -> bool {
        matches!(&self.state, AudioState::Assistant(turn) if turn.finishing)
    }

    pub fn release(&mut self, running: bool, playing: bool) {
        match std::mem::take(&mut self.state) {
            AudioState::Recording => {
                self.queue
                    .extend([MicEnd, ReportVrModule(Idle), VoiceReleased])
            }
            AudioState::Assistant(turn) => turn.end(running, playing, &mut self.queue),
            AudioState::Idle => {}
            AudioState::Call(_) => unreachable!("calls release through CallCommand::End"),
        }
    }
}

pub(super) fn discard<T>(rx: &mut Option<mpsc::Receiver<T>>) {
    if let Some(rx) = rx {
        for _ in 0..rx.len() {
            rx.try_recv().expect("session is the only receiver");
        }
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) fn audio_ready(&self) -> bool {
        self.audio.queue.is_empty()
            && self.writes.audio.is_none()
            && !matches!(self.prompt, Prompt::Waiting)
    }

    fn phone_state(&mut self, state: PhoneState) {
        match state {
            PhoneState::Reset => self.audio.phone = Phone::Idle,
            PhoneState::Active => self.audio.phone = Phone::Active,
            PhoneState::Idle if !matches!(self.audio.phone, Phone::Active) => {}
            PhoneState::Idle if self.audio.in_call() => self.audio.phone = Phone::Draining,
            PhoneState::Idle => self.recover_phone(),
        }
    }

    fn recover_phone(&mut self) {
        self.audio.phone = Phone::Idle;
        if self.vr_module != proto::VR_RUNNING {
            // CarWith reports idle three times at hangup, then once more later.
            self.audio.queue.extend([
                ReportVrModule(Idle),
                ReportVrModule(Idle),
                ReportVrModule(Idle),
            ]);
            if self.behavior.interrupt_vr_on_call_end()
                && matches!(self.audio.state, AudioState::Idle)
            {
                self.audio.queue.push_back(VrInterrupt);
            }
            self.audio.queue.push_back(RepeatIdleLater);
        }
    }

    // A queued call or source change can cancel the repeat even while a
    // module write blocks the host FIFO. Player deadlines remain independent.
    fn idle_repeat(&self) -> Option<Instant> {
        match self.audio.phone {
            Phone::RepeatAt(at) if self.host_rx.is_empty() => Some(at),
            _ => None,
        }
    }

    pub(super) fn audio_deadline(&self) -> Option<Instant> {
        if !self.audio_ready() {
            return None;
        }
        let stop = match &self.audio.state {
            AudioState::Assistant(turn) => turn.vr_stop_at,
            _ => None,
        };
        [self.prompt_deadline(), stop, self.idle_repeat()]
            .into_iter()
            .flatten()
            .min()
    }

    pub(super) fn audio_timeout(&mut self) {
        let now = Instant::now();
        if let AudioState::Assistant(turn) = &mut self.audio.state {
            if turn.vr_stop_at.is_some_and(|at| at <= now) {
                turn.vr_stop_at = None;
                self.audio
                    .queue
                    .extend([VrStop, VrInterrupt, VoiceReleased]);
                if turn.finishing {
                    self.audio.release(false, false);
                }
            }
        }
        if self.idle_repeat().is_some_and(|at| at <= now) {
            self.audio.phone = Phone::Idle;
            self.audio.queue.push_back(ReportVrModule(Idle));
        }
        self.prompt_timeout();
    }

    pub(super) fn mic_owner(&self) -> MicOwner {
        if self.audio.in_call() {
            MicOwner::Call
        } else {
            MicOwner::Voice
        }
    }

    pub(super) async fn host_command(&mut self, command: Option<HostCommand>) -> Result<()> {
        let running = self.vr_module == proto::VR_RUNNING;
        let playing = matches!(self.prompt, Prompt::Playing { .. });
        if matches!(
            command,
            Some(HostCommand::Assistant(AssistantCommand::Start { .. }))
        ) {
            self.feeds
                .as_ref()
                .unwrap()
                .navi
                .lock()
                .unwrap()
                .pending_starts -= 1;
        }
        if self.audio.finishing() && matches!(command, Some(HostCommand::Microphone(true))) {
            self.audio.release(running, playing);
        }
        match command {
            Some(HostCommand::Navigation(nav)) => self.dispatch(SessionEvent::Host(nav)).await?,
            Some(HostCommand::Call(cmd)) => self.plan_call(cmd),
            Some(HostCommand::PhoneState(state)) => self.phone_state(state),
            None => {
                self.audio.phone = Phone::Idle;
                self.plan_call(CallCommand::End);
                if !self.audio.in_call() {
                    self.audio.release(running, playing);
                }
            }
            _ if self.audio.in_call() => {
                tracing::debug!("carlife.voice_dropped reason=call_active")
            }
            Some(HostCommand::Microphone(on)) => match (&self.audio.state, on) {
                (AudioState::Idle, true) => {
                    self.audio.state = AudioState::Recording;
                    self.audio.queue.extend([ReportVrModule(Running), MicStart]);
                }
                (AudioState::Recording, false) => self.audio.release(running, playing),
                _ => {}
            },
            Some(HostCommand::Assistant(AssistantCommand::Start { microphone }))
                if self.audio.permits_navi() =>
            {
                self.audio.release(running, playing);
                self.close_navi();
                let mut turn = Turn::new(self.behavior.audio_profile().assistant);
                self.audio
                    .queue
                    .push_back(AssistantChanged(Some(turn.state(false))));
                if microphone {
                    turn.command(
                        AssistantCommand::Microphone(true),
                        false,
                        &Prompt::Closed,
                        &mut self.audio.queue,
                    );
                }
                self.audio.state = AudioState::Assistant(turn);
            }
            Some(HostCommand::Assistant(command)) => {
                if let AudioState::Assistant(turn) = &mut self.audio.state {
                    use AssistantCommand::*;
                    match command {
                        End => self.audio.release(running, playing),
                        Finish if !turn.has_tail(playing) => {
                            turn.finishing = true;
                            self.audio.release(running, false);
                        }
                        _ => turn.command(command, running, &self.prompt, &mut self.audio.queue),
                    }
                }
            }
        }
        Ok(())
    }

    fn plan_call(&mut self, command: CallCommand) {
        let audio = &mut self.audio;
        match command {
            CallCommand::Start { muted, microphone } if !audio.in_call() && !audio.muted_call => {
                audio.cancel_repeat();
                let mode = if muted {
                    CallMode::Muted
                } else {
                    self.behavior.audio_profile().call
                };
                audio.queue.push_back(CallChanged(Some(mode)));
                if mode == CallMode::Muted {
                    audio.muted_call = true;
                    return;
                }
                let playing = matches!(self.prompt, Prompt::Playing { .. });
                if playing && audio.permits_navi() {
                    audio.queue.push_back(TtsEnd);
                }
                // Calls interrupt playback immediately, before releasing VR.
                if let AudioState::Assistant(turn) = &mut audio.state {
                    turn.interrupt_vr(&mut audio.queue);
                }
                audio.release(self.vr_module == proto::VR_RUNNING, playing);
                if self.media_format.take().is_some() || self.media_streaming {
                    self.media_streaming = false;
                    audio.queue.push_back(MediaStop);
                }
                let (call, steps) = Call::new(mode, microphone);
                audio.state = AudioState::Call(call);
                audio.queue.push_back(WaitMedia);
                audio.queue.extend(steps);
            }
            CallCommand::Start { .. } => {}
            CallCommand::End if audio.muted_call => {
                audio.muted_call = false;
                audio.queue.push_back(CallChanged(None));
            }
            CallCommand::End => {
                if let AudioState::Call(call) = audio.state {
                    audio.queue.extend(call.end());
                    if call.mode != CallMode::DownlinkOnly {
                        audio.queue.push_back(VoiceReleased);
                    }
                    audio.queue.push_back(CallChanged(None));
                }
            }
            CallCommand::Microphone(on) => {
                if let AudioState::Call(call) = &mut audio.state {
                    audio.queue.extend(call.microphone(on));
                }
            }
            CallCommand::Pcm { timestamp_ms, data } => {
                if let AudioState::Call(call) = &audio.state {
                    audio.queue.extend(call.pcm(timestamp_ms, data));
                }
            }
        }
    }

    // Immediate steps drain in the same iteration. A stalled socket suspends
    // this queue only, leaving HU input, video and timer processing live.
    pub(super) async fn advance_audio(&mut self) -> Result<()> {
        while self.writes.audio.is_none() && !matches!(self.prompt, Prompt::Waiting) {
            let Some(next) = self.audio.queue.front() else {
                break;
            };
            if self.writes.module.is_some() && matches!(next, WaitNavi) {
                break;
            }
            if self.writes.media.is_some() && matches!(next, MediaStop | WaitMedia) {
                break;
            }
            match self.audio.queue.pop_front().unwrap() {
                CallChanged(mode) => {
                    if mode.is_none() && self.audio.in_call() {
                        let feeds = self.feeds.as_mut().unwrap();
                        discard(&mut feeds.media);
                        feeds.navi.lock().unwrap().discard();
                        self.audio.state = AudioState::Idle;
                    }
                    if mode.is_none() && matches!(self.audio.phone, Phone::Draining) {
                        self.recover_phone();
                    }
                    self.behavior.call_changed(mode);
                    self.ports.delegate.call_changed(mode);
                }
                WaitMedia => {}
                AssistantChanged(state) => self.ports.delegate.assistant_changed(state),
                DiscardNavi => {
                    let mut lane = self.feeds.as_ref().unwrap().navi.lock().unwrap();
                    // A later Start owns its own navigation boundary.
                    if lane.pending_starts == 0 {
                        lane.discard();
                    }
                }
                VoiceReleased => self.ports.delegate.voice_released(),
                Recording(on) => {
                    self.recording = on.then(|| self.mic_owner());
                    self.notify_state_changed();
                }
                TtsInit => {
                    self.prompt = Prompt::Waiting;
                    self.notify_state_changed();
                    self.dispatch(SessionEvent::TtsStarting).await?;
                }
                // HeadSwap cancels the delayed stop on START or new PCM.
                // Bound a START with no data too, so it cannot pin NAVI.
                HoldTts { tail_rate } => {
                    self.prompt = Prompt::Playing {
                        deadline: Instant::now() + TTS_HOLD,
                        tail_rate,
                    };
                }
                AssistantPcmWritten => {
                    self.prompt = Prompt::Playing {
                        deadline: Instant::now() + ASSISTANT_TTS_IDLE,
                        tail_rate: None,
                    }
                }
                PromptEnded => {
                    self.prompt = Prompt::Closed;
                    self.notify_state_changed();
                    self.dispatch(SessionEvent::TtsEnded).await?;
                    // A profile may have released NAVI. Finish that write before
                    // reopening capture, notifying the host or starting a call.
                    self.audio.queue.push_front(WaitNavi);
                }
                WaitNavi => {}
                WriteTtsInit { rate, channels } => {
                    if self.audio.in_call() {
                        self.prompt = Prompt::Call;
                    }
                    self.audio_write(NAVI_TTS_INIT, 0, &proto::media_init(rate, channels))
                        .await?;
                }
                TtsData { timestamp_ms, data } => {
                    if !self.audio.in_call() {
                        self.prompt = Prompt::Writing;
                        self.audio.queue.push_front(if self.audio.permits_navi() {
                            HoldTts { tail_rate: None }
                        } else {
                            AssistantPcmWritten
                        });
                    }
                    self.audio_write(NAVI_TTS_DATA, timestamp_ms, &data).await?;
                }
                TtsEnd => {
                    self.audio.queue.push_front(PromptEnded);
                    self.audio_write(NAVI_TTS_END, 0, &[]).await?;
                }
                MediaInit => {
                    self.audio_write(MEDIA_INIT, 0, &proto::media_init(48_000, 2))
                        .await?
                }
                MediaData { timestamp_ms, data } => {
                    self.audio_write(MEDIA_DATA, timestamp_ms, &data).await?
                }
                MusicIdle => {
                    let idle = proto::module_status(proto::MUSIC_MODULE, proto::MUSIC_IDLE);
                    self.audio_write(MODULE_STATUS, 0, &idle).await?;
                }
                MediaStop => self.audio_write(MEDIA_STOP, 0, &[]).await?,
                command @ (MicStart | MicEnd) => {
                    let on = command == MicStart;
                    self.audio.queue.push_front(Recording(on));
                    self.audio_write(if on { MIC_RECOG_START } else { MIC_RECORD_END }, 0, &[])
                        .await?;
                }
                command @ (SetVrModule(status) | ReportVrModule(status)) => {
                    let state = if status == Running {
                        proto::VR_RUNNING
                    } else {
                        proto::MODULE_IDLE
                    };
                    let body = proto::module_status(proto::VR_MODULE, state);
                    if matches!(command, SetVrModule(_)) {
                        self.audio.queue.push_front(ReportVrModule(status));
                        self.audio_write(VR_MODULE_STATUS, 0, &body).await?;
                    } else {
                        self.audio_write(MODULE_STATUS, 0, &body).await?;
                        self.audio.queue.push_front(VrReported(state));
                    }
                }
                RepeatIdleLater => self.audio.phone = Phone::RepeatAt(Instant::now() + VR_HOLD),
                HoldVr => {
                    let AudioState::Assistant(turn) = &mut self.audio.state else {
                        unreachable!("only an assistant reply holds Ch5");
                    };
                    turn.vr_stop_at = Some(Instant::now() + VR_HOLD);
                }
                VrInterrupt => self.audio_write(VR_AUDIO_INTERRUPT, 0, &[]).await?,
                VrReported(state) => {
                    self.vr_module = state;
                    if state == proto::VR_RUNNING {
                        self.audio.cancel_repeat();
                        // A stalled Ch1 writer must not use up the echo window.
                        self.behavior.vr_running_reported(Instant::now().into_std());
                    }
                }
                VrInit { rate, channels } => {
                    self.audio_write(VR_INIT, 0, &proto::media_init(rate, channels))
                        .await?;
                }
                VrData { timestamp_ms, data } => {
                    self.audio_write(VR_DATA, timestamp_ms, &data).await?
                }
                VrStop => self.audio_write(VR_STOP, 0, &[]).await?,
            }
        }
        Ok(())
    }

    async fn audio_write(&mut self, service: u32, timestamp_ms: u32, body: &[u8]) -> Result<()> {
        self.writes.audio = Some(self.start_write(service, timestamp_ms, body, ()).await?);
        Ok(())
    }
}

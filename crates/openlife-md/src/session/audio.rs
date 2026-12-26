//! One audio owner per connection. Commands plan a bounded batch of steps;
//! only the session drives it, one local write confirmation at a time.
use super::assistant::{AssistantState, Turn};
use super::behavior::{HostCommand, SessionEvent};
use super::call::{Call, CallCommand, CallMode};
use super::voice::{AssistantCommand, MicOwner, VrStatus};
use super::writes::Pending;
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

#[derive(Default)]
pub(super) struct Audio {
    phone_active: bool,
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
    /// Both assistant and call playback use mono PCM16 at 16 kHz on Ch5.
    VrInit,
    /// Signed little-endian 16-bit PCM in the announced format.
    VrData {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    /// Stop playback only.
    VrStop,
    VrInterrupt,
    HoldVr,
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
    ArmTts(Duration, Option<u32>),
    DiscardNavi,
    WaitNavi,
    VoiceReleased,
    AssistantChanged(Option<AssistantState>),
    CallChanged(Option<CallMode>),
    WaitMedia,
}

/// State commit paired with an in-flight audio write.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum AfterAudio {
    #[default]
    None,
    ArmTts(Duration, Option<u32>),
    PromptEnded,
    Recording(bool),
    VrReported(i32),
    ReportVrModule(VrStatus),
}

impl Audio {
    pub fn call_active(&self) -> bool {
        self.muted_call || self.in_call() || self.phone_active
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

    pub(super) fn navigation_ready(&self) -> bool {
        self.audio_ready() && (self.audio.permits_navi() || self.audio.finishing())
    }

    pub(super) fn audio_deadline(&self) -> Option<Instant> {
        if !self.audio_ready() {
            return None;
        }
        let stop = match &self.audio.state {
            AudioState::Assistant(turn) => turn.vr_stop_at,
            _ => None,
        };
        self.prompt.deadline().into_iter().chain(stop).min()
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
        if self.prompt.deadline().is_some_and(|at| at <= now) {
            if self.audio.finishing() {
                self.audio
                    .release(self.vr_module == proto::VR_RUNNING, true);
            } else {
                self.close_navi();
                if let AudioState::Assistant(turn) = &self.audio.state {
                    self.audio
                        .queue
                        .push_back(AssistantChanged(Some(turn.state(false))));
                }
            }
        }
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
        let playing = self.prompt.playing();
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
            Some(HostCommand::PhoneActive(active)) => self.audio.phone_active = active,
            None => {
                self.audio.phone_active = false;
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
                let turn = Turn::new(self.behavior.audio_profile().assistant);
                self.audio
                    .queue
                    .push_back(AssistantChanged(Some(turn.state(false))));
                self.audio.state = AudioState::Assistant(turn);
                if microphone {
                    self.audio.assistant_command(
                        AssistantCommand::Microphone(true),
                        false,
                        &Prompt::Closed,
                    );
                }
            }
            Some(HostCommand::Assistant(command)) => {
                self.audio.assistant_command(command, running, &self.prompt);
            }
        }
        Ok(())
    }

    pub(super) fn stop_music_for_takeover(&mut self) {
        if self.media_format.take().is_some() || self.media_streaming {
            self.media_streaming = false;
            self.audio.queue.push_back(MediaStop);
        }
    }

    fn plan_call(&mut self, command: CallCommand) {
        let audio = &mut self.audio;
        match command {
            CallCommand::Start { muted, microphone } if !audio.in_call() && !audio.muted_call => {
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
                let playing = self.prompt.playing();
                if playing && audio.permits_navi() {
                    audio.queue.push_back(TtsEnd);
                }
                // Calls interrupt playback immediately, before releasing VR.
                if let AudioState::Assistant(turn) = &mut audio.state {
                    turn.interrupt_vr(&mut audio.queue);
                }
                audio.release(self.vr_module == proto::VR_RUNNING, playing);
                self.stop_music_for_takeover();
                let (call, steps) = Call::new(mode, microphone);
                self.audio.state = AudioState::Call(call);
                // Media::Ended can still have a STOP in flight.
                self.audio.queue.push_back(WaitMedia);
                self.audio.queue.extend(steps);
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
                    self.behavior.call_changed(mode);
                    self.ports.delegate.call_changed(mode);
                }
                AssistantChanged(state) => self.ports.delegate.assistant_changed(state),
                DiscardNavi => {
                    let mut lane = self.feeds.as_ref().unwrap().navi.lock().unwrap();
                    // A later Start owns its own navigation boundary.
                    if lane.pending_starts == 0 {
                        lane.discard();
                    }
                }
                VoiceReleased => self.ports.delegate.voice_released(),
                TtsInit => {
                    self.prompt = Prompt::Waiting;
                    self.notify_state_changed();
                    self.dispatch(SessionEvent::TtsStarting).await?;
                }
                ArmTts(after, tail_rate) => {
                    self.prompt = Prompt::Playing {
                        deadline: Instant::now() + after,
                        tail_rate,
                    };
                }
                WaitNavi | WaitMedia => {}
                WriteTtsInit { rate, channels } => {
                    self.audio_write(
                        NAVI_TTS_INIT,
                        0,
                        &proto::media_init(rate, channels),
                        AfterAudio::None,
                    )
                    .await?;
                }
                TtsData { timestamp_ms, data } => {
                    let after = if !self.audio.in_call() {
                        self.prompt = Prompt::Open;
                        let idle = if self.audio.permits_navi() {
                            TTS_HOLD
                        } else {
                            ASSISTANT_TTS_IDLE
                        };
                        AfterAudio::ArmTts(idle, None)
                    } else {
                        AfterAudio::None
                    };
                    self.audio_write(NAVI_TTS_DATA, timestamp_ms, &data, after)
                        .await?;
                }
                TtsEnd => {
                    self.audio_write(NAVI_TTS_END, 0, &[], AfterAudio::PromptEnded)
                        .await?;
                }
                MediaInit => {
                    self.audio_write(
                        MEDIA_INIT,
                        0,
                        &proto::media_init(48_000, 2),
                        AfterAudio::None,
                    )
                    .await?
                }
                MediaData { timestamp_ms, data } => {
                    self.audio_write(MEDIA_DATA, timestamp_ms, &data, AfterAudio::None)
                        .await?
                }
                MusicIdle => {
                    let idle = proto::module_status(proto::MUSIC_MODULE, proto::MUSIC_IDLE);
                    self.audio_write(MODULE_STATUS, 0, &idle, AfterAudio::None)
                        .await?;
                }
                MediaStop => {
                    self.audio_write(MEDIA_STOP, 0, &[], AfterAudio::None)
                        .await?
                }
                command @ (MicStart | MicEnd) => {
                    let on = command == MicStart;
                    self.audio_write(
                        if on { MIC_RECOG_START } else { MIC_RECORD_END },
                        0,
                        &[],
                        AfterAudio::Recording(on),
                    )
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
                        self.audio_write(
                            VR_MODULE_STATUS,
                            0,
                            &body,
                            AfterAudio::ReportVrModule(status),
                        )
                        .await?;
                    } else {
                        self.audio_write(MODULE_STATUS, 0, &body, AfterAudio::VrReported(state))
                            .await?;
                    }
                }
                HoldVr => {
                    let AudioState::Assistant(turn) = &mut self.audio.state else {
                        unreachable!("only an assistant reply holds Ch5");
                    };
                    turn.vr_stop_at = Some(Instant::now() + VR_HOLD);
                }
                VrInterrupt => {
                    self.audio_write(VR_AUDIO_INTERRUPT, 0, &[], AfterAudio::None)
                        .await?
                }
                VrInit => {
                    self.audio_write(VR_INIT, 0, &proto::media_init(16_000, 1), AfterAudio::None)
                        .await?
                }
                VrData { timestamp_ms, data } => {
                    self.audio_write(VR_DATA, timestamp_ms, &data, AfterAudio::None)
                        .await?
                }
                VrStop => self.audio_write(VR_STOP, 0, &[], AfterAudio::None).await?,
            }
        }
        Ok(())
    }

    pub(super) async fn finish_audio_write(&mut self, after: AfterAudio) -> Result<()> {
        match after {
            AfterAudio::None => {}
            AfterAudio::ArmTts(delay, tail_rate) => {
                self.prompt = Prompt::Playing {
                    deadline: Instant::now() + delay,
                    tail_rate,
                };
            }
            AfterAudio::PromptEnded => {
                self.prompt = Prompt::Closed;
                self.notify_state_changed();
                self.dispatch(SessionEvent::TtsEnded).await?;
                // A profile may have released NAVI. Finish that write before
                // reopening capture, notifying the host or starting a call.
                self.audio.queue.push_front(WaitNavi);
            }
            AfterAudio::Recording(on) => {
                self.recording = on.then(|| self.mic_owner());
                self.notify_state_changed();
            }
            AfterAudio::VrReported(state) => {
                self.vr_module = state;
                if state == proto::VR_RUNNING {
                    // A stalled Ch1 writer must not use up the echo window.
                    self.behavior.vr_running_reported(Instant::now().into_std());
                }
            }
            AfterAudio::ReportVrModule(status) => {
                self.audio.queue.push_front(ReportVrModule(status));
            }
        }
        Ok(())
    }

    async fn audio_write(
        &mut self,
        service: u32,
        timestamp_ms: u32,
        body: &[u8],
        after: AfterAudio,
    ) -> Result<()> {
        match self.submit_confirmed(service, timestamp_ms, body).await? {
            openlife_proto::transport::WriteStart::Done => self.finish_audio_write(after).await,
            openlife_proto::transport::WriteStart::Pending(done) => {
                self.writes.audio = Some(Pending::new(service, done, after));
                Ok(())
            }
        }
    }
}

//! Independent microphone, VR module and playback writes on the session FIFO.
use super::Session;
use crate::{frame, proto, service::*};
use anyhow::Result;
use openlife_proto::transport::Sender;

/// Explicit assistant intent from the host. A wake key alone never selects a direction.
/// Use Start to select a mode, or Listen/Reply directly for profile VR behavior.
#[derive(Debug, PartialEq, Eq)]
pub enum AssistantCommand {
    /// Select a mode for this turn. None uses the profile default.
    Start {
        mode: Option<crate::AssistantMode>,
        microphone: bool,
    },
    /// Change capture demand during an explicit turn.
    Microphone(bool),
    Listen,
    /// Begin a reply, including a direct answer without a prior Listen.
    Reply,
    /// Begin a TTS reply at a specific sample rate in Hz.
    ReplyAt {
        rate: u32,
    },
    /// Mono PCM16LE at 16 kHz or the rate given to ReplyAt.
    /// The timestamp is relative to the reply.
    Data {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    /// Stop only this reply. An explicit turn may contain several replies.
    ReplyEnded,
    /// Finish or cancel the current turn.
    End,
}

/// VR module state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VrStatus {
    Idle,
    Running,
}

/// Each command affects only the named operation. The caller sequences
/// playback explicitly and can stop recording while the module stays running.
#[derive(Debug, PartialEq, Eq)]
pub enum AudioCommand {
    /// Enable [crate::link::Voice::mic] after MIC_RECOG_START is written.
    MicStart,
    /// Disable microphone delivery with MIC_RECORD_END.
    MicEnd,
    /// Write VR_MODULE_STATUS first, then MODULE_STATUS.
    SetVrModule(VrStatus),
    /// Report MODULE_STATUS on Ch1 alone.
    ReportVrModule(VrStatus),
    /// Announce a playback format without changing the microphone or module.
    VrInit { rate: u32, channels: u16 },
    /// Signed little-endian 16-bit PCM in the announced format.
    VrData { timestamp_ms: u32, data: Vec<u8> },
    /// Stop playback only.
    VrStop,
}

impl AudioCommand {
    pub(super) fn validate(&self) -> bool {
        match self {
            Self::VrInit { rate, channels }
                if *rate == 0 || *rate > i32::MAX as u32 || *channels == 0 =>
            {
                tracing::warn!(rate, channels, "invalid VR playback format");
                false
            }
            Self::VrData { data, .. } if data.len() > frame::max_body(frame::VR) as usize => {
                tracing::warn!(bytes = data.len(), "PCM exceeds VR channel limit");
                false
            }
            _ => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MicOwner {
    Voice,
    Call,
}

pub(super) enum AfterWrite {
    Done,
    Recording(bool),
    VrPlayback(Option<u32>),
    PromptPcm,
    ReportVr(VrStatus),
    VoiceReleased,
}

impl<W: Sender> Session<'_, W> {
    pub(super) fn mic_owner(&self) -> MicOwner {
        if self.calls.owns_audio() {
            MicOwner::Call
        } else {
            MicOwner::Voice
        }
    }

    pub(super) fn vr_reported(&mut self, state: i32) {
        // A later snapshot joins the same ordered command lane.
        self.vr_module = state;
        if state == proto::VR_RUNNING {
            self.behavior
                .vr_running_reported(super::Instant::now().into_std());
        }
    }

    pub(super) async fn audio_command(&mut self, command: AudioCommand) -> Result<()> {
        use AudioCommand::*;
        let write = match command {
            MicStart | MicEnd => {
                let on = command == MicStart;
                self.start_write(
                    if on { MIC_RECOG_START } else { MIC_RECORD_END },
                    0,
                    &[],
                    AfterWrite::Recording(on),
                )
                .await?
            }
            SetVrModule(status) | ReportVrModule(status) => {
                let state = match status {
                    VrStatus::Idle => proto::MODULE_IDLE,
                    VrStatus::Running => proto::VR_RUNNING,
                };
                let body = proto::module_status(proto::VR_MODULE, state);
                if matches!(command, SetVrModule(_)) {
                    self.start_write(VR_MODULE_STATUS, 0, &body, AfterWrite::ReportVr(status))
                        .await?
                } else {
                    let after = if status == VrStatus::Idle && self.writes.audio_tail.len() == 0 {
                        AfterWrite::VoiceReleased
                    } else {
                        AfterWrite::Done
                    };
                    let write = self.start_write(MODULE_STATUS, 0, &body, after).await?;
                    self.vr_reported(state);
                    write
                }
            }
            VrInit { rate, channels } => {
                self.start_write(
                    VR_INIT,
                    0,
                    &proto::media_init(rate, channels),
                    AfterWrite::VrPlayback(Some(rate)),
                )
                .await?
            }
            VrData { timestamp_ms, data } => {
                self.start_write(VR_DATA, timestamp_ms, &data, AfterWrite::Done)
                    .await?
            }
            VrStop => {
                self.start_write(VR_STOP, 0, &[], AfterWrite::VrPlayback(None))
                    .await?
            }
        };
        self.writes.audio = Some(write);
        Ok(())
    }

    pub(super) async fn audio_written(&mut self, after: AfterWrite) -> Result<()> {
        match after {
            AfterWrite::Done => {}
            AfterWrite::Recording(on) => {
                self.recording = on.then(|| self.mic_owner());
                self.notify_state_changed();
            }
            AfterWrite::PromptPcm => self.arm_prompt_timeout(),
            AfterWrite::VrPlayback(rate) => self.speech.vr_playback_written(rate),
            AfterWrite::VoiceReleased => self.voice_released(),
            AfterWrite::ReportVr(status) => {
                return self
                    .audio_command(AudioCommand::ReportVrModule(status))
                    .await;
            }
        }
        if let Some(next) = self.writes.audio_tail.next() {
            self.audio_command(next).await?;
        }
        Ok(())
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn start_audio(&mut self, writes: Vec<AudioCommand>) -> Result<()> {
        let mut commands = writes.into_iter();
        let Some(first) = commands.next() else {
            return Ok(());
        };
        self.writes.audio_tail = commands;
        self.audio_command(first).await
    }
}

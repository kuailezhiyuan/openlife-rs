//! Independent microphone, VR module and playback writes on the session FIFO.
use super::{Result, Sender, Session};
use crate::{frame, proto, service::*};

/// State reported on both the VR and command channels.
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

impl<W: Sender> Session<'_, W> {
    pub(super) async fn audio_command(&mut self, command: AudioCommand) -> Result<()> {
        use AudioCommand::*;
        match command {
            MicStart | MicEnd => {
                let on = command == MicStart;
                self.confirm(if on { MIC_RECOG_START } else { MIC_RECORD_END }, 0, &[])
                    .await?;
                self.mic_recording = on;
            }
            SetVrModule(status) => {
                let state = match status {
                    VrStatus::Idle => proto::MODULE_IDLE,
                    VrStatus::Running => proto::VR_RUNNING,
                };
                let body = proto::module_status(proto::VR_MODULE, state);
                self.confirm(VR_MODULE_STATUS, 0, &body).await?;
                self.confirm(MODULE_STATUS, 0, &body).await?;
                self.vr_module = state;
            }
            VrInit { rate, channels } => {
                self.confirm(VR_INIT, 0, &proto::media_init(rate, channels))
                    .await?;
            }
            VrData { timestamp_ms, data } => {
                self.confirm(VR_DATA, timestamp_ms, &data).await?;
            }
            VrStop => self.confirm(VR_STOP, 0, &[]).await?,
        }
        Ok(())
    }
}

//! Ch4 shares the ordered audio queue. Only the first PCM waits for NAVI.
use super::audio::{AudioState, AudioStep::*};
use super::{Prompt, Session, TTS_HOLD};
use crate::{frame, proto};
use openlife_proto::{media::Navi, transport::Sender};
use tokio::time::Instant;

impl Prompt {
    pub(super) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Playing { deadline, .. } => Some(*deadline),
            _ => None,
        }
    }

    pub(super) fn playing(&self) -> bool {
        matches!(self, Self::Playing { .. })
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) fn send_navi(&mut self, item: Navi) {
        match item {
            Navi::Format { rate, channels } => {
                let format = (rate, channels);
                if self.begin_guidance() {
                    let step = if self.navi_format == Some(format) {
                        ArmTts(TTS_HOLD, None)
                    } else {
                        TtsEnd
                    };
                    self.audio.queue.push_back(step);
                }
                self.navi_format = Some(format);
            }
            Navi::Pcm { timestamp_ms, data } => {
                let cap = frame::max_body(frame::TTS);
                if data.len() > cap as usize {
                    tracing::warn!(
                        timestamp_ms,
                        bytes = data.len(),
                        cap,
                        "oversized navigation PCM"
                    );
                    return;
                }
                if !self.begin_guidance() {
                    self.audio.queue.push_back(TtsInit);
                }
                self.audio.queue.push_back(TtsData { timestamp_ms, data });
            }
            Navi::Ended => {
                if self.audio.permits_navi() && self.prompt.playing() {
                    self.audio.queue.push_back(ArmTts(TTS_HOLD, None));
                }
            }
        }
    }

    // Only a format or valid PCM can interrupt the assistant's final tail.
    // Return whether the current Ch4 player belongs to navigation.
    fn begin_guidance(&mut self) -> bool {
        if self.audio.finishing() {
            self.audio
                .release(self.vr_module == proto::VR_RUNNING, self.prompt.playing());
            return false;
        }
        self.prompt.playing()
    }

    pub(super) fn emit_tts_init(&mut self) {
        if !matches!(self.prompt, Prompt::Waiting) {
            tracing::warn!("EmitTtsInit without a pending prompt");
            return;
        }
        self.prompt = Prompt::Open;
        let (rate, channels) = match &self.audio.state {
            AudioState::Call(_) => (16_000, 1),
            AudioState::Assistant(turn) => (turn.tts_rate().expect("TTS segment"), 1),
            _ => self.navi_format.unwrap_or((16_000, 1)),
        };
        self.audio.queue.push_front(WriteTtsInit { rate, channels });
    }

    pub(super) fn close_navi(&mut self) {
        if self.prompt.playing() {
            self.audio.queue.push_back(TtsEnd);
        }
    }
}

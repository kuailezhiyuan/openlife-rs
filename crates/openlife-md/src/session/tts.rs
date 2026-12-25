//! Ch4 shares the ordered audio queue. Only the first PCM waits for NAVI.
use super::audio::{AudioState, AudioStep::*};
use super::{Prompt, Session};
use crate::{frame, proto};
use openlife_proto::{media::Navi, transport::Sender};
use tokio::time::Instant;

impl<W: Sender> Session<'_, W> {
    pub(super) fn send_navi(&mut self, item: Navi) {
        let takeover = self.audio.finishing();
        let running = self.vr_module == proto::VR_RUNNING;
        let playing = matches!(self.prompt, Prompt::Playing { .. });
        match item {
            Navi::Format { rate, channels } => {
                if takeover {
                    self.audio.release(running, playing);
                } else if self.navi_format != Some((rate, channels)) {
                    self.close_navi();
                } else {
                    self.hold_navi();
                }
                self.navi_format = Some((rate, channels));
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
                if takeover {
                    self.audio.release(running, playing);
                }
                if takeover || matches!(self.prompt, Prompt::Closed) {
                    self.audio.queue.push_back(TtsInit);
                }
                self.audio.queue.push_back(TtsData { timestamp_ms, data });
            }
            Navi::Ended if takeover => {}
            Navi::Ended => self.hold_navi(),
        }
    }

    pub(super) fn emit_tts_init(&mut self) {
        if !matches!(self.prompt, Prompt::Waiting) {
            tracing::warn!("EmitTtsInit without a pending prompt");
            return;
        }
        self.prompt = Prompt::Writing;
        let (rate, channels) = match &self.audio.state {
            AudioState::Call(_) => (16_000, 1),
            AudioState::Assistant(turn) => (turn.tts_rate().expect("TTS segment"), 1),
            _ => self.navi_format.unwrap_or((16_000, 1)),
        };
        self.audio.queue.push_front(WriteTtsInit { rate, channels });
    }

    fn hold_navi(&mut self) {
        if matches!(self.prompt, Prompt::Playing { .. }) {
            self.audio.queue.push_back(HoldTts { tail_rate: None });
        }
    }

    pub(super) fn close_navi(&mut self) {
        if matches!(self.prompt, Prompt::Playing { .. }) {
            self.audio.queue.push_back(TtsEnd);
        }
    }

    pub(super) fn prompt_deadline(&self) -> Option<Instant> {
        match self.prompt {
            Prompt::Playing { deadline, .. } => Some(deadline),
            _ => None,
        }
    }

    pub(super) fn prompt_timeout(&mut self) {
        if self
            .prompt_deadline()
            .is_some_and(|at| at <= Instant::now())
        {
            if self.audio.finishing() {
                let running = self.vr_module == proto::VR_RUNNING;
                self.audio.release(running, true);
                return;
            }
            self.close_navi();
            if let AudioState::Assistant(turn) = &self.audio.state {
                self.audio
                    .queue
                    .push_back(AssistantChanged(Some(turn.state(false))));
            }
        }
    }
}

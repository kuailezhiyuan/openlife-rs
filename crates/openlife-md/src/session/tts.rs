//! Ch4 TTS navigation prompt lifecycle.

use anyhow::Result;
use openlife_proto::media::Navi;
use openlife_proto::service::*;
use openlife_proto::transport::Sender;
use tokio::time::Instant;

use super::behavior::SessionEvent;
use super::voice::AfterWrite;
use super::{Prompt, Session, TTS_IDLE};
use crate::proto;

impl<W: Sender> Session<'_, W> {
    pub(super) async fn send_navi(&mut self, item: Navi) -> Result<()> {
        match item {
            Navi::Format { rate, channels } => {
                if self.navi_format != Some((rate, channels)) {
                    self.close_navi().await?;
                    self.navi_format = Some((rate, channels));
                }
                Ok(())
            }
            Navi::Pcm { timestamp_ms, data } if matches!(self.prompt, Prompt::Closed) => {
                self.prompt = Prompt::Buffered { timestamp_ms, data };
                self.notify_state_changed();
                self.dispatch(SessionEvent::TtsStarting).await
            }
            Navi::Pcm { timestamp_ms, data } => self.prompt_pcm(timestamp_ms, &data).await,
            Navi::Ended => self.close_navi().await,
        }
    }

    pub(super) async fn emit_tts_init(&mut self) -> Result<()> {
        if matches!(self.prompt, Prompt::CallPending) {
            self.prompt = Prompt::Call;
            return self
                .call_write(NAVI_TTS_INIT, 0, &proto::media_init(16_000, 1))
                .await;
        }
        let Prompt::Buffered { timestamp_ms, data } = &mut self.prompt else {
            tracing::warn!("EmitTtsInit without a buffered prompt");
            return Ok(());
        };
        let (timestamp_ms, data) = (*timestamp_ms, std::mem::take(data));
        let (rate, channels) = self
            .speech
            .tts_rate()
            .map(|rate| (rate, 1))
            .or(self.navi_format)
            .unwrap_or((16_000, 1));
        self.send(NAVI_TTS_INIT, &proto::media_init(rate, channels))
            .await?;
        self.prompt_pcm(timestamp_ms, &data).await
    }

    async fn prompt_pcm(&mut self, timestamp_ms: u32, data: &[u8]) -> Result<()> {
        if self.speech.tts_rate().is_some() {
            self.writes.audio = Some(
                self.start_write(NAVI_TTS_DATA, timestamp_ms, data, AfterWrite::PromptPcm)
                    .await?,
            );
        } else {
            self.send_frame(NAVI_TTS_DATA, timestamp_ms, data).await?;
            self.arm_prompt_timeout();
        }
        Ok(())
    }

    pub(super) fn arm_prompt_timeout(&mut self) {
        self.prompt = Prompt::Playing {
            deadline: Instant::now() + TTS_IDLE,
        };
    }

    pub(super) async fn close_navi(&mut self) -> Result<()> {
        if matches!(self.prompt, Prompt::Playing { .. } | Prompt::Call) {
            self.writes.tts_end = Some(self.start_write(NAVI_TTS_END, 0, &[], ()).await?);
            self.prompt = Prompt::Closed;
        }
        Ok(())
    }
}

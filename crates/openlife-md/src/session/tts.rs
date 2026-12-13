//! Ch4 prompt boundaries. The host can delay the first frame and request
//! local write notifications. Only the host knows what should precede INIT.
use super::{Session, TTS_IDLE};
use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use openlife_proto::{
    frame,
    media::Navi,
    proto,
    service::{NAVI_TTS_DATA, NAVI_TTS_END, NAVI_TTS_INIT},
    transport::Sender,
};
use tokio::{sync::oneshot, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtsMode {
    /// Ordinary transport acceptance, no further notifications.
    Direct,
    /// Notify the delegate after each complete INIT and END write.
    Confirmed,
}

#[derive(Debug)]
pub enum TtsEvent {
    /// The first PCM is buffered. Reply once to release it. Dropping the
    /// reply without a decision terminates this session.
    Starting(oneshot::Sender<TtsMode>),
    /// Local write completion, not a head-unit acknowledgement.
    InitWritten(Instant),
    EndWritten(Instant),
}

pub(super) struct FirstFrame {
    timestamp_ms: u32,
    data: Vec<u8>,
}

pub(super) enum Ready {
    Start(TtsMode, FirstFrame),
    InitWritten(FirstFrame),
    EndWritten,
}

// Retain the same waiter across select rounds. There is at most one pending
// boundary and at most one frame outside the bounded outlet.
pub(super) type Pending = BoxFuture<'static, Result<Ready>>;

impl<W: Sender> Session<'_, W> {
    pub(super) async fn send_navi(&mut self, item: Navi) -> Result<Option<Pending>> {
        match item {
            Navi::Format { rate, channels } => {
                if self.navi_format == Some((rate, channels)) {
                    return Ok(None);
                }
                let pending = self.close_navi().await?;
                self.navi_format = Some((rate, channels));
                Ok(pending)
            }
            Navi::Pcm { timestamp_ms, data } if self.navi_open.is_none() => {
                let (reply, decision) = oneshot::channel();
                self.ports.delegate.tts(TtsEvent::Starting(reply))?;
                Ok(Some(Box::pin(async move {
                    let mode = decision
                        .await
                        .context("TTS coordinator dropped start reply")?;
                    Ok(Ready::Start(mode, FirstFrame { timestamp_ms, data }))
                })))
            }
            Navi::Pcm { timestamp_ms, data } => {
                self.prompt_pcm(timestamp_ms, &data).await?;
                Ok(None)
            }
            Navi::Ended => self.close_navi().await,
        }
    }

    pub(super) async fn resume_prompt(&mut self, ready: Ready) -> Result<Option<Pending>> {
        let first = match ready {
            Ready::Start(mode, first) => {
                let (rate, channels) = self.navi_format.unwrap_or((16_000, 1));
                let body = proto::media_init(rate, channels);
                tracing::info!(rate, channels, "carlife.tts.init");
                self.navi_open = Some(mode);
                if mode == TtsMode::Confirmed {
                    return self
                        .prompt_boundary(NAVI_TTS_INIT, &body, Ready::InitWritten(first))
                        .await
                        .map(Some);
                }
                self.send(NAVI_TTS_INIT, &body).await?;
                first
            }
            Ready::InitWritten(first) => {
                self.ports
                    .delegate
                    .tts(TtsEvent::InitWritten(Instant::now()))?;
                first
            }
            Ready::EndWritten => {
                self.ports
                    .delegate
                    .tts(TtsEvent::EndWritten(Instant::now()))?;
                return Ok(None);
            }
        };
        self.prompt_pcm(first.timestamp_ms, &first.data).await?;
        Ok(None)
    }

    async fn prompt_pcm(&mut self, timestamp_ms: u32, data: &[u8]) -> Result<()> {
        self.send_frame(NAVI_TTS_DATA, timestamp_ms, data).await?;
        self.nav_deadline = Some(Instant::now() + TTS_IDLE);
        Ok(())
    }

    // Explicit end, format change and silence close the player exactly once.
    pub(super) async fn close_navi(&mut self) -> Result<Option<Pending>> {
        self.nav_deadline = None;
        let Some(mode) = self.navi_open.take() else {
            return Ok(None);
        };
        tracing::debug!("carlife.tts.end");
        if mode == TtsMode::Confirmed {
            return self
                .prompt_boundary(NAVI_TTS_END, &[], Ready::EndWritten)
                .await
                .map(Some);
        }
        self.send(NAVI_TTS_END, &[]).await?;
        Ok(None)
    }

    async fn prompt_boundary(&mut self, service: u32, body: &[u8], next: Ready) -> Result<Pending> {
        let channel = service >> 16;
        let done = self
            .writer
            .start_confirmed(frame::Chunk {
                channel,
                body: frame::encode(channel, service, 0, body),
            })
            .await
            .with_context(|| format!("submit TTS {service:#010x}"))?;
        Ok(Box::pin(async move {
            done.await
                .with_context(|| format!("write TTS {service:#010x}"))?;
            Ok(next)
        }))
    }
}

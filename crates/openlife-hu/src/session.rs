mod audio;
mod handshake;
mod video;
mod writes;

use crate::{Command, Config, Event, TraceDirection, TraceEntry};
use anyhow::{ensure, Context, Result};
use futures_util::{stream, StreamExt};
use openlife_proto::{
    frame, proto,
    service::*,
    transport::{Receiver, Transport},
    Chunk, ContentCipher, RsaKeyExchange, VideoEncoderInfo,
};
use std::{collections::VecDeque, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::{self, Instant},
};
use writes::Writes;

const MAX_EARLY_VIDEO: usize = 8;
const MAX_EARLY_VIDEO_BYTES: usize = 512 * 1024;

struct Session<F> {
    phase: Phase,
    emit: F,
    started_at: Instant,
    deadline: Instant,
    config: Config,
    writes: Writes,
    heartbeat: time::Interval,
    early_video: VecDeque<Event>,
    early_video_bytes: usize,
    mobile: Option<proto::MobileIdentity>,
    challenge_nonce: Option<String>,
    data_subscribe_queried: bool,
    admitted: bool,
    admit_acked: bool,
    encrypt_ready: bool,
    pre_rsa: Option<(RsaKeyExchange, String)>,
    rsa_requested: bool,
    rsa_exchange: Option<RsaKeyExchange>,
    seed_decrypt_rx: Option<oneshot::Receiver<std::result::Result<ContentCipher, &'static str>>>,
    pending_cipher: Option<ContentCipher>,
    decrypt_cipher: Option<ContentCipher>,
}

enum After {
    Sent,
    Ready(VideoEncoderInfo),
    Pause,
    Resume,
    Reject(&'static str),
}

/// The transport must support confirmed writes.
/// Commands are processed after Ready. Closing the queue then ends the session.
/// The event sink must not block. Paused phones can stop sending video heartbeats,
/// so the video receive timeout restarts on resume.
pub async fn run<T: Transport>(
    transport: T,
    config: Config,
    mut commands: mpsc::Receiver<Command>,
    emit: impl FnMut(Event),
) -> Result<()> {
    video::check_video(config.video)?;
    let (reader, mut tx) = transport.split();
    let mut pause_sent = false;
    let mut retry_at = Instant::now() + Duration::from_millis(1500);
    let mut heartbeat = time::interval(Duration::from_secs(1));
    heartbeat.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let timeout = config.timeout;
    let (pre_rsa_tx, mut pre_rsa_rx) = oneshot::channel();
    let mut pre_rsa_pending = config.dialect == crate::HandshakeDialect::CarWithEncrypted41;
    if pre_rsa_pending {
        tokio::task::spawn_blocking(move || {
            let _ = pre_rsa_tx.send(RsaKeyExchange::generate(&mut rand::thread_rng()));
        });
    }
    let started_at = Instant::now();
    let trace = config.trace.clone();
    let mut session = Session {
        phase: Phase::Version,
        started_at,
        deadline: started_at + timeout,
        config,
        emit,
        writes: Writes::with_trace(trace, started_at),
        heartbeat,
        early_video: VecDeque::new(),
        early_video_bytes: 0,
        mobile: None,
        challenge_nonce: None,
        data_subscribe_queried: false,
        admitted: false,
        admit_acked: false,
        encrypt_ready: false,
        pre_rsa: None,
        rsa_requested: false,
        rsa_exchange: None,
        seed_decrypt_rx: None,
        pending_cipher: None,
        decrypt_cipher: None,
    };
    session.version()?;
    // Keep partial reads alive across ticks and writes, including on a shared USB stream.
    let incoming = stream::try_unfold(reader, |mut reader| async move {
        reader.recv().await.map(|chunk| chunk.map(|c| (c, reader)))
    });
    tokio::pin!(incoming);
    let deadline_sleep = time::sleep_until(session.deadline);
    tokio::pin!(deadline_sleep);
    let write_deadline_sleep = time::sleep_until(started_at + timeout);
    tokio::pin!(write_deadline_sleep);
    let retry_sleep = time::sleep_until(retry_at);
    tokio::pin!(retry_sleep);
    let mut eof = false;
    loop {
        let next = session.writes.next();
        if eof && next.is_none() {
            ensure!(session.phase.ready(), "MD disconnected during handshake");
            return Ok(());
        }
        let idle = next.is_none();
        let write_service = next.as_ref().map_or(0, |w| w.service());
        if !idle {
            write_deadline_sleep
                .as_mut()
                .reset(Instant::now() + timeout);
        }
        let pending = async {
            if let Some(write) = next {
                write.confirm(&mut tx).await
            } else {
                std::future::pending().await
            }
        };
        tokio::pin!(pending);
        // Submission itself can block on a serial transport. Keep polling both halves
        // without cancelling a partial write when the phone sends more frames.
        loop {
            let seed_pending = session.seed_decrypt_rx.is_some();
            tokio::select! {
                result = &mut pre_rsa_rx, if pre_rsa_pending => {
                    pre_rsa_pending = false;
                    let pair = result
                        .context("RSA key generation cancelled")?
                        .map_err(|e| anyhow::anyhow!(e))?;
                    session.on_pre_rsa_ready(pair)?;
                }
                result = async {
                    match session.seed_decrypt_rx.as_mut() {
                        Some(rx) => rx.await,
                        None => std::future::pending().await,
                    }
                }, if seed_pending => {
                    session.seed_decrypt_rx = None;
                    let cipher = result
                        .context("AES seed decryption cancelled")?
                        .map_err(|e| anyhow::anyhow!(e))?;
                    session.on_aes_seed_ready(cipher)?;
                }
                result = &mut pending, if !idle => session.written(result?)?,
                _ = &mut write_deadline_sleep, if !idle => {
                    anyhow::bail!("HU write timed out for {:#x}", write_service);
                }
                _ = &mut deadline_sleep, if idle && !matches!(session.phase, Phase::Paused) => {
                    if Instant::now() < session.deadline {
                        deadline_sleep.as_mut().reset(session.deadline);
                    } else {
                        anyhow::bail!("HU session timed out during {}", session.phase.name());
                    }
                }
                _ = &mut retry_sleep, if idle && session.config.resume_usb && matches!(session.phase, Phase::Version) => {
                    retry_at = Instant::now() + Duration::from_millis(1500);
                    retry_sleep.as_mut().reset(retry_at);
                    if !pause_sent {
                        pause_sent = true;
                        #[cfg(feature = "usb")]
                        tracing::debug!("No USB version reply after 1.5s, retrying with PAUSE then VERSION");
                        session.writes.send(HU_VIDEO_ENCODER_PAUSE, &[], After::Sent)?;
                    } else {
                        #[cfg(feature = "usb")]
                        tracing::debug!("Waiting for phone USB accessory permission / VERSION reply, retrying VERSION");
                    }
                    session.version()?;
                }
                chunk = incoming.next(), if !eof => {
                    match chunk.transpose().context("receive MD frame")? {
                        // Drain the peer until our rejection is written, without dispatching further events.
                        Some(_) if matches!(session.phase, Phase::Rejecting) => {}
                        Some(chunk) => session.handle(chunk)?,
                        None => eof = true,
                    }
                    if !idle { continue; }
                }
                _ = session.heartbeat.tick(), if idle && session.phase.ready() => {
                    session.writes.send(VIDEO_HEARTBEAT, &[], After::Sent)?;
                }
                command = commands.recv(), if idle && session.phase.ready() => match command {
                    None => return Ok(()),
                    Some(command) => session.command(command)?,
                }
            }
            if !idle || !session.writes.is_empty() || eof {
                break;
            }
        }
    }
}

impl<F: FnMut(Event)> Session<F> {
    fn handle(&mut self, chunk: Chunk) -> Result<()> {
        frame::validate_inner(chunk.channel, &chunk.body).context("receive MD frame")?;
        let mut msg = frame::decode_owned(chunk.channel, chunk.body).context("invalid MD frame")?;
        if let Some(cipher) = &self.decrypt_cipher {
            // Xiaomi 4.1 encrypts CMD, VIDEO, TTS, VR, and MEDIA_INIT, while MEDIA_DATA remains raw PCM.
            if !msg.body.is_empty() && msg.service_type != MEDIA_DATA {
                cipher
                    .decrypt_in_place(&mut msg.body)
                    .map_err(|e| anyhow::anyhow!("decrypt {:#x}: {e}", msg.service_type))?;
            }
        }
        if let Some(tx) = &self.config.trace {
            let _ = tx.send(TraceEntry {
                direction: TraceDirection::Rx,
                at_us: self.started_at.elapsed().as_micros() as u64,
                channel: chunk.channel,
                service_type: msg.service_type,
                timestamp_ms: msg.timestamp_ms,
                body: msg.body.clone(),
            });
        }
        match msg.service_type {
            service if audio::is_audio(service) => (self.emit)(Event::Audio(msg)),
            VIDEO_ENCODER_INIT_DONE => self.start(&msg.body)?,
            VIDEO_DATA | VIDEO_HEARTBEAT
                if matches!(
                    self.phase,
                    Phase::Playing | Phase::Starting | Phase::Resuming
                ) =>
            {
                if matches!(self.phase, Phase::Playing) {
                    self.deadline = Instant::now() + self.config.timeout;
                    if msg.service_type == VIDEO_DATA {
                        if let Some(probe) = &self.config.probe {
                            probe
                                .video_sync
                                .store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                if msg.service_type == VIDEO_DATA && !msg.body.is_empty() {
                    let event = Event::Video {
                        timestamp_ms: msg.timestamp_ms.context("missing video timestamp")?,
                        data: msg.body,
                    };
                    if matches!(self.phase, Phase::Playing) {
                        (self.emit)(event);
                    } else {
                        let incoming_bytes = match &event {
                            Event::Video { data, .. } => data.len(),
                            _ => 0,
                        };
                        while self.early_video.len() >= MAX_EARLY_VIDEO
                            || (!self.early_video.is_empty()
                                && self.early_video_bytes + incoming_bytes > MAX_EARLY_VIDEO_BYTES)
                        {
                            if let Some(Event::Video { data, .. }) = self.early_video.pop_front() {
                                self.early_video_bytes =
                                    self.early_video_bytes.saturating_sub(data.len());
                            }
                        }
                        self.early_video_bytes += incoming_bytes;
                        self.early_video.push_back(event);
                    }
                }
            }
            _ => self.handshake(msg)?,
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Rejecting,
    Version,
    Identity,
    Admission32,
    Challenge,
    KeyExchange,
    Init,
    Starting,
    Resuming,
    Playing,
    Paused,
}

impl Phase {
    fn ready(self) -> bool {
        matches!(self, Self::Playing | Self::Paused)
    }
    fn name(self) -> &'static str {
        match self {
            Self::Rejecting => "authentication rejection",
            Self::Version => "version negotiation",
            Self::Identity => "MD_INFO",
            Self::Admission32 => "admission",
            Self::Challenge => "authentication",
            Self::KeyExchange => "content encryption key exchange",
            Self::Init | Self::Starting => "video initialization",
            Self::Resuming => "video resume",
            Self::Playing => "video playback",
            Self::Paused => "pause",
        }
    }
}

//! Plaintext CarLife head unit. The caller owns rendering and audio playback.
#[cfg(feature = "usb")]
pub mod usb;

use anyhow::{ensure, Context, Result};
use openlife_proto::{
    auth, frame, proto,
    service::*,
    transport::{Receiver, Sender, Transport},
    Chunk, DeviceInfo, InputEvent, Message, StatisticInfo, VideoEncoderInfo,
};
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::{self, Instant},
};

#[derive(Debug, Clone)]
pub struct Config<'a> {
    pub version: (i32, i32),
    pub device: DeviceInfo,
    pub statistics: StatisticInfo<'a>,
    pub features: &'a [(&'a str, i32)],
    pub video: VideoEncoderInfo,
    /// Retry VERSION once after PAUSE on a persistent USB session.
    pub resume_usb: bool,
    pub timeout: Duration,
}

impl Default for Config<'_> {
    fn default() -> Self {
        Self {
            version: (4, 2),
            device: DeviceInfo {
                model: "OpenLife".into(),
                ..Default::default()
            },
            statistics: StatisticInfo {
                channel: "20000002",
                ..Default::default()
            },
            features: &[],
            video: VideoEncoderInfo {
                width: 1280,
                height: 720,
                frame_rate: 30,
            },
            resume_usb: false,
            timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Input(InputEvent),
    Pause,
    Resume,
}

#[derive(Debug)]
pub enum Event {
    Ready {
        mobile: proto::MobileIdentity,
        video: VideoEncoderInfo,
    },
    Video {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    /// Native MEDIA, TTS and VR messages including format and playback controls.
    /// Independent audio lanes can deliver frames before the handshake.
    Audio(Message),
}

/// The transport must support confirmed writes.
/// Commands are processed after Ready. Closing the queue then ends the session.
/// The event sink must not block. Paused phones can stop sending video heartbeats,
/// so the video receive timeout restarts on resume.
pub async fn run<T: Transport>(
    transport: T,
    config: Config<'_>,
    commands: mpsc::Receiver<Command>,
    emit: impl FnMut(Event),
) -> Result<()> {
    check_video(config.video)?;
    let (mut rx, tx) = transport.split();
    // Both futures run on this task. Audio must keep flowing even when a
    // control write is waiting for the phone to read a shared stream.
    let emit = std::sync::Mutex::new(emit);
    let deliver = |event| emit.lock().unwrap()(event);
    let (frames, incoming) = mpsc::channel(8);
    let reader = async move {
        while let Some(frame) = rx.recv().await.transpose() {
            let message = frame.and_then(|chunk| {
                frame::validate_inner(chunk.channel, &chunk.body)?;
                frame::decode(chunk.channel, &chunk.body).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid MD frame")
                })
            });
            if let Ok(
                msg @ Message {
                    service_type:
                        MEDIA_INIT | MEDIA_DATA | MEDIA_STOP | MEDIA_PAUSE | MEDIA_RESUME_PLAY
                        | NAVI_TTS_INIT | NAVI_TTS_DATA | NAVI_TTS_END | VR_INIT | VR_DATA | VR_STOP,
                    ..
                },
            ) = message
            {
                deliver(Event::Audio(msg));
                continue;
            }
            let failed = message.is_err();
            frames
                .send(message)
                .await
                .expect("session owns the receiver");
            if failed {
                return;
            }
        }
    };
    let session = session(tx, incoming, config, commands, deliver);
    tokio::pin!(session);
    tokio::select! {
        result = &mut session => result,
        () = reader => session.await,
    }
}

async fn session(
    tx: impl Sender,
    mut incoming: mpsc::Receiver<std::io::Result<Message>>,
    config: Config<'_>,
    mut commands: mpsc::Receiver<Command>,
    mut emit: impl FnMut(Event),
) -> Result<()> {
    let mut writer = Writer {
        tx,
        timeout: config.timeout,
    };
    let (major, minor) = config.version;
    writer
        .send(HU_PROTOCOL_VERSION, &proto::protocol_version(major, minor))
        .await?;
    let mut phase = Phase::Version;
    let mut retry = config.resume_usb;
    let retry_at = Instant::now() + Duration::from_secs(2);
    let mut deadline = Instant::now() + config.timeout;
    let mut heartbeat = time::interval(Duration::from_secs(1));
    heartbeat.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    loop {
        let message = loop {
            tokio::select! {
                _ = time::sleep_until(deadline), if !matches!(phase, Phase::Paused) => anyhow::bail!("HU session timed out during {}", phase.name()),
                _ = time::sleep_until(retry_at), if retry && matches!(phase, Phase::Version) => {
                    retry = false;
                    eprintln!("No USB version reply after 2s, retrying with PAUSE then VERSION");
                    writer.send(HU_VIDEO_ENCODER_PAUSE, &[]).await?;
                    writer.send(HU_PROTOCOL_VERSION, &proto::protocol_version(major, minor)).await?;
                }
                chunk = incoming.recv() => break chunk.transpose().context("receive MD frame")?,
                _ = heartbeat.tick(), if phase.ready() => writer.send(VIDEO_HEARTBEAT, &[]).await?,
                command = commands.recv(), if phase.ready() => match command {
                    None => return Ok(()),
                    Some(Command::Input(event)) => writer.send(event.service_type(), &event.encode()).await?,
                    Some(Command::Pause) if matches!(phase, Phase::Playing) => {
                        writer.send(HU_VIDEO_ENCODER_PAUSE, &[]).await?;
                        phase = Phase::Paused;
                    }
                    Some(Command::Resume) if matches!(phase, Phase::Paused) => {
                        writer.send(HU_VIDEO_ENCODER_START, &[]).await?;
                        phase = Phase::Playing;
                        deadline = Instant::now() + config.timeout;
                    }
                    Some(Command::Pause | Command::Resume) => {}
                }
            }
        };
        let Some(msg) = message else {
            ensure!(phase.ready(), "MD disconnected during handshake");
            return Ok(());
        };
        let body = &msg.body;
        match msg.service_type {
            MATCH_STATUS => {
                ensure!(
                    proto::decode_protocol_version_match_status(body) == Some(proto::MATCH),
                    "protocol version mismatch"
                );
                if matches!(phase, Phase::Version) {
                    phase = Phase::Identity;
                }
            }
            MD_INFO if matches!(phase, Phase::Identity) => {
                let mobile = proto::decode_mobile_identity(body).context("invalid MD_INFO")?;
                writer
                    .send(
                        HU_STATISTIC_INFO,
                        &proto::statistic_info(&config.statistics),
                    )
                    .await?;
                writer
                    .send(HU_INFO, &proto::device_info(&config.device))
                    .await?;
                let nonce = format!("{:032x}", rand::random::<u128>());
                writer
                    .send(
                        HU_AUTHEN_REQUEST,
                        &proto::authen_request(&format!("2.0;{nonce}")),
                    )
                    .await?;
                phase = Phase::Challenge {
                    mobile,
                    nonce,
                    legal: false,
                };
            }
            MD_AUTHEN_RESULT => {
                ensure!(
                    proto::decode_authen_result(body) == Some(true),
                    "MD rejected HU channel"
                );
                if let Phase::Challenge { legal, .. } = &mut phase {
                    *legal = true;
                }
            }
            FEATURE_CONFIG_REQUEST => {
                writer
                    .send(
                        HU_FEATURE_CONFIG_RESPONSE,
                        &proto::feature_configs(config.features),
                    )
                    .await?
            }
            MD_AUTHEN_RESPONSE => {
                let Phase::Challenge {
                    mobile,
                    nonce,
                    legal,
                } = phase
                else {
                    anyhow::bail!("unexpected MD_AUTHEN_RESPONSE")
                };
                let expected = auth::answer_md5_v2(&mobile, &nonce);
                let accepted =
                    legal && proto::decode_authen_response(body) == Some(expected.as_str());
                writer
                    .send(HU_AUTHEN_RESULT, &proto::authen_result(accepted))
                    .await?;
                ensure!(legal, "missing MD_AUTHEN_RESULT during challenge");
                ensure!(accepted, "invalid MD challenge response");
                writer
                    .send(
                        HU_VIDEO_ENCODER_INIT,
                        &proto::video_encoder_info(config.video),
                    )
                    .await?;
                phase = Phase::Init(mobile);
            }
            VIDEO_ENCODER_INIT_DONE => {
                let Phase::Init(mobile) = phase else {
                    anyhow::bail!("unexpected VIDEO_ENCODER_INIT_DONE")
                };
                let video =
                    proto::checked_video_encoder_info(body).context("invalid video format")?;
                check_video(video)?;
                writer.send(HU_VIDEO_ENCODER_START, &[]).await?;
                phase = Phase::Playing;
                heartbeat.reset();
                deadline = Instant::now() + config.timeout;
                emit(Event::Ready { mobile, video });
            }
            VIDEO_DATA | VIDEO_HEARTBEAT if matches!(phase, Phase::Playing) => {
                deadline = Instant::now() + config.timeout;
                if msg.service_type == VIDEO_DATA && !body.is_empty() {
                    emit(Event::Video {
                        timestamp_ms: msg.timestamp_ms.unwrap(),
                        data: msg.body,
                    });
                }
            }
            _ => {}
        }
    }
}

fn check_video(video: VideoEncoderInfo) -> Result<()> {
    ensure!(
        video.width > 0 && video.height > 0 && video.frame_rate > 0,
        "invalid video format {video:?}"
    );
    Ok(())
}

enum Phase {
    Version,
    Identity,
    Challenge {
        mobile: proto::MobileIdentity,
        nonce: String,
        legal: bool,
    },
    Init(proto::MobileIdentity),
    Playing,
    Paused,
}

impl Phase {
    fn ready(&self) -> bool {
        matches!(self, Self::Playing | Self::Paused)
    }
    fn name(&self) -> &'static str {
        match self {
            Self::Version => "version negotiation",
            Self::Identity => "MD_INFO",
            Self::Challenge { .. } => "authentication",
            Self::Init(_) => "video initialization",
            Self::Playing => "video playback",
            Self::Paused => "pause",
        }
    }
}

struct Writer<W> {
    tx: W,
    timeout: Duration,
}
impl<W: Sender> Writer<W> {
    async fn send(&mut self, service: u32, body: &[u8]) -> Result<()> {
        let channel = service >> 16;
        ensure!(
            body.len() <= frame::max_body(channel) as usize,
            "oversized HU message {service:#x}"
        );
        let chunk = Chunk {
            channel,
            body: frame::encode(channel, service, 0, body),
        };
        time::timeout(self.timeout, self.tx.send_confirmed(chunk))
            .await
            .with_context(|| format!("HU write timed out for {service:#x}"))??;
        Ok(())
    }
}

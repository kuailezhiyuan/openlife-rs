mod audio;
mod handshake;
mod video;
mod writes;

use crate::{Command, Config, Event};
use anyhow::{ensure, Context, Result};
use openlife_proto::{
    frame, proto,
    service::*,
    transport::{Receiver, Sender, Transport},
    Message,
};
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::{self, Instant},
};
use writes::Writer;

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
    video::check_video(config.video)?;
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
            let message = match message {
                Ok(msg) if audio::is_audio(msg.service_type) => {
                    deliver(Event::Audio(msg));
                    continue;
                }
                other => other,
            };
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
    handshake::version(&mut writer, config.version).await?;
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
                    handshake::version(&mut writer, config.version).await?;
                }
                chunk = incoming.recv() => break chunk.transpose().context("receive MD frame")?,
                _ = heartbeat.tick(), if phase.ready() => writer.send(VIDEO_HEARTBEAT, &[]).await?,
                command = commands.recv(), if phase.ready() => match command {
                    None => return Ok(()),
                    Some(Command::Input(event)) => writer.input(event).await?,
                    Some(Command::Pause) if matches!(phase, Phase::Playing) => phase.pause(&mut writer).await?,
                    Some(Command::Resume) if matches!(phase, Phase::Paused) => {
                        phase.resume(&mut writer).await?;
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
            VIDEO_ENCODER_INIT_DONE => {
                let Phase::Init(mobile) = phase else {
                    anyhow::bail!("unexpected VIDEO_ENCODER_INIT_DONE")
                };
                let video = video::start(&mut writer, body).await?;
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
            _ => phase = handshake::receive(phase, &mut writer, &config, msg).await?,
        }
    }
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

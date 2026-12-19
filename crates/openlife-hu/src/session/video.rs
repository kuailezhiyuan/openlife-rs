use super::{After, Phase, Session};
use crate::{Command, Event};
use anyhow::{ensure, Context, Result};
use openlife_proto::{frame, proto, service::*, VehicleData, VideoEncoderInfo};
use std::sync::atomic::Ordering;
use tokio::time::Instant;

pub(super) fn check_video(video: VideoEncoderInfo) -> Result<()> {
    ensure!(
        video.width > 0 && video.height > 0 && video.frame_rate > 0,
        "invalid video format {video:?}"
    );
    Ok(())
}

impl<F: FnMut(Event)> Session<F> {
    pub(super) fn start(&mut self, body: &[u8]) -> Result<()> {
        ensure!(
            self.phase == Phase::Init,
            "unexpected VIDEO_ENCODER_INIT_DONE"
        );
        self.phase = Phase::Starting;
        if let Some(probe) = &self.config.probe {
            probe.started.store(true, Ordering::Relaxed);
        }
        let video = proto::checked_video_encoder_info(body).context("invalid video format")?;
        check_video(video)?;
        self.writes
            .send(HU_VIDEO_ENCODER_START, &[], After::Ready(video))
    }

    pub(super) fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Input(event) => {
                self.writes
                    .send(event.service_type(), &event.encode(), After::Sent)
            }
            Command::Pause if matches!(self.phase, Phase::Playing) => {
                self.writes.send(HU_VIDEO_ENCODER_PAUSE, &[], After::Pause)
            }
            Command::Resume if matches!(self.phase, Phase::Paused) => {
                self.phase = Phase::Resuming;
                self.writes.send(HU_VIDEO_ENCODER_START, &[], After::Resume)
            }
            Command::Pause | Command::Resume => Ok(()),
            Command::Vehicle(data) => {
                let ts = match &data {
                    VehicleData::Speed(s) => s.timestamp_ms.unwrap_or(0) as u32,
                    VehicleData::Gps(g) => g.timestamp_ms.unwrap_or(0) as u32,
                    VehicleData::Gyroscope(g) => g.timestamp_ms.unwrap_or(0) as u32,
                    VehicleData::Acceleration(a) => a.timestamp_ms.unwrap_or(0) as u32,
                    VehicleData::Oil(_) => 0,
                };
                self.writes.send_on_channel(
                    frame::VEHICLE,
                    data.service_type(),
                    ts,
                    &data.encode(),
                    After::Sent,
                )
            }
            Command::Gear(gear) => self.writes.send_on_channel(
                frame::VEHICLE,
                HU_CAR_DATA_GEAR,
                0,
                &proto::gear_info(gear),
                After::Sent,
            ),
            Command::Raw { service_type, body } => {
                self.writes.send(service_type, &body, After::Sent)
            }
            Command::RawFrame(chunk) => {
                frame::validate_inner(chunk.channel, &chunk.body)
                    .context("invalid HU raw frame")?;
                let msg =
                    frame::decode_ref(chunk.channel, &chunk.body).expect("validated inner frame");
                self.writes.send_on_channel(
                    chunk.channel,
                    msg.service_type,
                    msg.timestamp_ms.unwrap_or(0),
                    msg.body,
                    After::Sent,
                )
            }
        }
    }

    pub(super) fn written(&mut self, after: After) -> Result<()> {
        match after {
            After::Sent => (),
            After::Reject(reason) => anyhow::bail!(reason),
            After::Ready(video) => {
                ensure!(
                    self.phase == Phase::Starting,
                    "unexpected VIDEO_ENCODER_INIT_DONE"
                );
                let mobile = self.mobile.take().context("missing MD_INFO")?;
                self.phase = Phase::Playing;
                self.heartbeat.reset();
                self.deadline = Instant::now() + self.config.timeout;
                (self.emit)(Event::Ready { mobile, video });
            }
            After::Pause => self.phase = Phase::Paused,
            After::Resume => {
                self.phase = Phase::Playing;
                self.deadline = Instant::now() + self.config.timeout;
            }
        }
        if self.phase == Phase::Playing {
            self.early_video_bytes = 0;
            for event in self.early_video.drain(..) {
                (self.emit)(event);
            }
        }
        Ok(())
    }
}

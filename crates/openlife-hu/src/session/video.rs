use super::{Phase, Writer};
use anyhow::{ensure, Context, Result};
use openlife_proto::{proto, service::*, transport::Sender, VideoEncoderInfo};

pub(super) fn check_video(video: VideoEncoderInfo) -> Result<()> {
    ensure!(
        video.width > 0 && video.height > 0 && video.frame_rate > 0,
        "invalid video format {video:?}"
    );
    Ok(())
}

pub(super) async fn init(writer: &mut Writer<impl Sender>, video: VideoEncoderInfo) -> Result<()> {
    writer
        .send(HU_VIDEO_ENCODER_INIT, &proto::video_encoder_info(video))
        .await
}

pub(super) async fn start(
    writer: &mut Writer<impl Sender>,
    body: &[u8],
) -> Result<VideoEncoderInfo> {
    let video = proto::checked_video_encoder_info(body).context("invalid video format")?;
    check_video(video)?;
    writer.send(HU_VIDEO_ENCODER_START, &[]).await?;
    Ok(video)
}

impl Phase {
    pub(super) async fn pause(&mut self, writer: &mut Writer<impl Sender>) -> Result<()> {
        writer.send(HU_VIDEO_ENCODER_PAUSE, &[]).await?;
        *self = Phase::Paused;
        Ok(())
    }

    pub(super) async fn resume(&mut self, writer: &mut Writer<impl Sender>) -> Result<()> {
        writer.send(HU_VIDEO_ENCODER_START, &[]).await?;
        *self = Phase::Playing;
        Ok(())
    }
}

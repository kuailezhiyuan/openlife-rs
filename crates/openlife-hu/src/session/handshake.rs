use super::{video, Phase, Writer};
use crate::Config;
use anyhow::{ensure, Context, Result};
use openlife_proto::{auth, proto, service::*, transport::Sender, Message};

pub(super) async fn version(
    writer: &mut Writer<impl Sender>,
    (major, minor): (i32, i32),
) -> Result<()> {
    writer
        .send(HU_PROTOCOL_VERSION, &proto::protocol_version(major, minor))
        .await
}

pub(super) async fn receive(
    mut phase: Phase,
    writer: &mut Writer<impl Sender>,
    config: &Config<'_>,
    msg: Message,
) -> Result<Phase> {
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
            let accepted = legal && proto::decode_authen_response(body) == Some(expected.as_str());
            writer
                .send(HU_AUTHEN_RESULT, &proto::authen_result(accepted))
                .await?;
            ensure!(legal, "missing MD_AUTHEN_RESULT during challenge");
            ensure!(accepted, "invalid MD challenge response");
            video::init(writer, config.video).await?;
            phase = Phase::Init(mobile);
        }
        _ => {}
    }
    Ok(phase)
}

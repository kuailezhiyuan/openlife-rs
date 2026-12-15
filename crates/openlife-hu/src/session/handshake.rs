use super::{After, Phase, Session};
use anyhow::{ensure, Context, Result};
use openlife_proto::{auth, proto, service::*, Message};

impl<F> Session<'_, F> {
    pub(super) fn version(&mut self) -> Result<()> {
        let (major, minor) = self.config.version;
        self.writes.send(
            HU_PROTOCOL_VERSION,
            &proto::protocol_version(major, minor),
            After::Sent,
        )
    }

    pub(super) fn handshake(&mut self, msg: Message) -> Result<()> {
        let body = &msg.body;
        match msg.service_type {
            MATCH_STATUS => {
                ensure!(
                    proto::decode_protocol_version_match_status(body) == Some(proto::MATCH),
                    "protocol version mismatch"
                );
                if matches!(self.phase, Phase::Version) {
                    self.phase = Phase::Identity;
                }
            }
            MD_INFO if matches!(self.phase, Phase::Identity) => {
                let mobile = proto::decode_mobile_identity(body).context("invalid MD_INFO")?;
                self.writes.send(
                    HU_STATISTIC_INFO,
                    &proto::statistic_info(&self.config.statistics),
                    After::Sent,
                )?;
                self.writes.send(
                    HU_INFO,
                    &proto::device_info(&self.config.device),
                    After::Sent,
                )?;
                let nonce = format!("{:032x}", rand::random::<u128>());
                self.writes.send(
                    HU_AUTHEN_REQUEST,
                    &proto::authen_request(&format!("2.0;{nonce}")),
                    After::Sent,
                )?;
                self.phase = Phase::Challenge {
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
                if let Phase::Challenge { legal, .. } = &mut self.phase {
                    *legal = true;
                }
            }
            FEATURE_CONFIG_REQUEST => self.writes.send(
                HU_FEATURE_CONFIG_RESPONSE,
                &proto::feature_configs(self.config.features),
                After::Sent,
            )?,
            MD_AUTHEN_RESPONSE => {
                let Phase::Challenge {
                    mobile,
                    nonce,
                    legal,
                } = std::mem::replace(&mut self.phase, Phase::Rejecting)
                else {
                    anyhow::bail!("unexpected MD_AUTHEN_RESPONSE")
                };
                let expected = auth::answer_md5_v2(&mobile, &nonce);
                let after = if !legal {
                    After::Reject("missing MD_AUTHEN_RESULT during challenge")
                } else if self.config.strict_auth
                    && proto::decode_authen_response(body) != Some(expected.as_str())
                {
                    After::Reject("invalid MD challenge response")
                } else {
                    After::Sent
                };
                let accepted = matches!(after, After::Sent);
                self.writes
                    .send(HU_AUTHEN_RESULT, &proto::authen_result(accepted), after)?;
                if accepted {
                    self.writes.send(
                        HU_VIDEO_ENCODER_INIT,
                        &proto::video_encoder_info(self.config.video),
                        After::Sent,
                    )?;
                    self.phase = Phase::Init(mobile);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

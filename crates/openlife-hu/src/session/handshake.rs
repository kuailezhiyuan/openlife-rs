use super::{After, Phase, Session};
use crate::{Event, HandshakeDialect};
use anyhow::{ensure, Context, Result};
use openlife_proto::{auth, proto, service::*, Message, RsaKeyExchange};
use std::sync::atomic::Ordering;

impl<F: FnMut(Event)> Session<F> {
    pub(super) fn version(&mut self) -> Result<()> {
        let (major, minor) = self.config.version;
        self.writes.send(
            HU_PROTOCOL_VERSION,
            &proto::protocol_version(major, minor),
            After::Sent,
        )
    }

    fn decode_mobile(&self, body: &[u8]) -> Result<proto::MobileIdentity> {
        let lenient = !self.config.strict_auth
            || matches!(
                self.config.dialect,
                HandshakeDialect::SystemPlain30 | HandshakeDialect::SystemPlain32
            );
        if lenient {
            proto::decode_mobile_identity_lenient(body).context("invalid MD_INFO")
        } else {
            proto::decode_mobile_identity(body).context("invalid MD_INFO")
        }
    }

    pub(super) fn on_pre_rsa_ready(&mut self, pair: (RsaKeyExchange, String)) -> Result<()> {
        if self.rsa_requested {
            self.rsa_requested = false;
            self.rsa_exchange = Some(pair.0);
            self.writes.send(
                HU_RSA_PUBLIC_KEY,
                &proto::crypto_payload(&pair.1),
                After::Sent,
            )?;
        } else {
            self.pre_rsa = Some(pair);
        }
        Ok(())
    }

    pub(super) fn on_aes_seed_ready(
        &mut self,
        cipher: openlife_proto::ContentCipher,
    ) -> Result<()> {
        self.pending_cipher = Some(cipher);
        self.writes.send(HU_AES_ACK, &[], After::Sent)
    }

    fn maybe_ack_admission(&mut self) -> Result<()> {
        if self.admitted
            && !self.admit_acked
            && matches!(
                self.config.dialect,
                HandshakeDialect::SystemPlain32 | HandshakeDialect::CarWithEncrypted41
            )
        {
            self.admit_acked = true;
            self.writes.send(HU_MD_AUTH_RESULT_ACK, &[], After::Sent)?;
        }
        Ok(())
    }

    fn maybe_query_data_subscribe(&mut self) -> Result<()> {
        if self.config.query_data_subscribe_before_info && !self.data_subscribe_queried {
            self.data_subscribe_queried = true;
            self.writes
                .send(HU_DATA_SUBSCRIBE, &proto::data_subscribe(&[0]), After::Sent)?;
        }
        Ok(())
    }

    fn on_mobile_identity(&mut self, mobile: proto::MobileIdentity) -> Result<()> {
        self.mobile = Some(mobile);
        self.maybe_query_data_subscribe()?;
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
        match self.config.dialect {
            HandshakeDialect::Standard | HandshakeDialect::CarWithEncrypted41 => {
                if self.config.dialect == HandshakeDialect::CarWithEncrypted41 {
                    self.maybe_ack_admission()?;
                }
                let nonce = format!("{:032x}", rand::random::<u128>());
                self.writes.send(
                    HU_AUTHEN_REQUEST,
                    &proto::authen_request(&format!("2.0;{nonce}")),
                    After::Sent,
                )?;
                self.challenge_nonce = Some(nonce);
                self.phase = Phase::Challenge;
            }
            HandshakeDialect::SystemPlain30 => {
                self.writes.send(
                    HU_VIDEO_ENCODER_INIT,
                    &proto::video_encoder_info(self.config.video),
                    After::Sent,
                )?;
                self.phase = Phase::Init;
            }
            HandshakeDialect::SystemPlain32 => {
                if self.admitted {
                    self.maybe_ack_admission()?;
                    self.writes.send(
                        HU_VIDEO_ENCODER_INIT,
                        &proto::video_encoder_info(self.config.video),
                        After::Sent,
                    )?;
                    self.phase = Phase::Init;
                } else {
                    self.phase = Phase::Admission32;
                }
            }
        }
        Ok(())
    }

    pub(super) fn handshake(&mut self, msg: Message) -> Result<()> {
        let body = &msg.body;
        match msg.service_type {
            MATCH_STATUS => {
                let matched =
                    proto::decode_protocol_version_match_status(body) == Some(proto::MATCH);
                if let Some(probe) = &self.config.probe {
                    if matched {
                        probe.version_matched.store(true, Ordering::Relaxed);
                    } else {
                        probe.version_rejected.store(true, Ordering::Relaxed);
                    }
                }
                ensure!(matched, "protocol version mismatch");
                if self.phase == Phase::Version {
                    self.maybe_query_data_subscribe()?;
                    if let Some(mobile) = self.mobile.take() {
                        self.on_mobile_identity(mobile)?;
                    } else {
                        self.phase = Phase::Identity;
                    }
                }
            }
            MD_INFO if self.phase == Phase::Version => {
                self.mobile = Some(self.decode_mobile(body)?);
            }
            MD_INFO if self.phase == Phase::Identity => {
                let mobile = self.decode_mobile(body)?;
                self.on_mobile_identity(mobile)?;
            }
            MD_AUTHEN_RESULT => {
                ensure!(
                    proto::decode_authen_result(body) == Some(true),
                    "MD rejected HU channel"
                );
                self.admitted = true;
                match self.phase {
                    Phase::Challenge => {
                        if self.config.dialect == HandshakeDialect::CarWithEncrypted41 {
                            self.maybe_ack_admission()?;
                        }
                    }
                    Phase::KeyExchange => {
                        self.maybe_ack_admission()?;
                        if self.encrypt_ready {
                            self.writes.send(
                                HU_VIDEO_ENCODER_INIT,
                                &proto::video_encoder_info(self.config.video),
                                After::Sent,
                            )?;
                            self.phase = Phase::Init;
                        }
                    }
                    Phase::Admission32 => {
                        self.maybe_ack_admission()?;
                        self.writes.send(
                            HU_VIDEO_ENCODER_INIT,
                            &proto::video_encoder_info(self.config.video),
                            After::Sent,
                        )?;
                        self.phase = Phase::Init;
                    }
                    _ => {}
                }
            }
            FEATURE_CONFIG_REQUEST => {
                let pairs: Vec<(&str, i32)> = self
                    .config
                    .features
                    .iter()
                    .map(|(k, v)| (k.as_ref(), *v))
                    .collect();
                let payload = if let Some(bt) = &self.config.bt_features {
                    proto::feature_configs_with_bt(&pairs, bt.audio_support, &bt.name, &bt.mac)
                } else {
                    proto::feature_configs(&pairs)
                };
                self.writes
                    .send(HU_FEATURE_CONFIG_RESPONSE, &payload, After::Sent)?;
            }
            MD_AUTHEN_RESPONSE => {
                ensure!(
                    self.phase == Phase::Challenge,
                    "unexpected MD_AUTHEN_RESPONSE"
                );
                let mobile = self.mobile.as_ref().context("missing MD_INFO")?;
                let nonce = self
                    .challenge_nonce
                    .as_deref()
                    .context("missing challenge nonce")?;
                let expected = auth::answer_md5_v2(mobile, nonce);
                let after = if !self.admitted
                    && self.config.dialect != HandshakeDialect::CarWithEncrypted41
                {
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
                    if self.config.dialect == HandshakeDialect::CarWithEncrypted41 {
                        self.phase = Phase::KeyExchange;
                    } else {
                        self.writes.send(
                            HU_VIDEO_ENCODER_INIT,
                            &proto::video_encoder_info(self.config.video),
                            After::Sent,
                        )?;
                        self.phase = Phase::Init;
                    }
                } else {
                    self.phase = Phase::Rejecting;
                }
            }
            MD_RSA_KEY_REQUEST => {
                ensure!(
                    self.config.dialect == HandshakeDialect::CarWithEncrypted41
                        && self.phase == Phase::KeyExchange
                        && self.rsa_exchange.is_none()
                        && !self.rsa_requested,
                    "unexpected MD_RSA_KEY_REQUEST"
                );
                if let Some(probe) = &self.config.probe {
                    probe.authentication.store(true, Ordering::Relaxed);
                }
                if let Some((exchange, pub_b64)) = self.pre_rsa.take() {
                    self.rsa_exchange = Some(exchange);
                    self.writes.send(
                        HU_RSA_PUBLIC_KEY,
                        &proto::crypto_payload(&pub_b64),
                        After::Sent,
                    )?;
                } else {
                    self.rsa_requested = true;
                }
            }
            MD_AES_SEED => {
                ensure!(
                    self.config.dialect == HandshakeDialect::CarWithEncrypted41
                        && self.phase == Phase::KeyExchange
                        && self.pending_cipher.is_none()
                        && self.seed_decrypt_rx.is_none(),
                    "unexpected MD_AES_SEED"
                );
                let exchange = self
                    .rsa_exchange
                    .clone()
                    .context("MD_AES_SEED before RSA key")?;
                let seed_b64 = proto::decode_crypto_payload(body)
                    .context("invalid MD_AES_SEED payload")?
                    .to_owned();
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.seed_decrypt_rx = Some(rx);
                tokio::task::spawn_blocking(move || {
                    let _ = tx.send(exchange.decrypt_seed(&seed_b64));
                });
            }
            MD_ENCRYPT_READY => {
                ensure!(
                    self.config.dialect == HandshakeDialect::CarWithEncrypted41
                        && body.is_empty()
                        && self.phase == Phase::KeyExchange,
                    "unexpected MD_ENCRYPT_READY"
                );
                let cipher = self
                    .pending_cipher
                    .take()
                    .context("MD_ENCRYPT_READY before MD_AES_SEED")?;
                self.writes.enable_encryption(cipher.clone());
                self.decrypt_cipher = Some(cipher);
                self.encrypt_ready = true;
                if self.admitted {
                    self.maybe_ack_admission()?;
                    self.writes.send(
                        HU_VIDEO_ENCODER_INIT,
                        &proto::video_encoder_info(self.config.video),
                        After::Sent,
                    )?;
                    self.phase = Phase::Init;
                }
            }
            _ if self.phase.ready() => (self.emit)(Event::Control(msg)),
            _ => {}
        }
        Ok(())
    }
}

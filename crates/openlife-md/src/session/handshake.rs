//! Phone-mode wire behavior observed in YegorkaPomidorka/headswap
//! c531d54507fc512badfcce82034ef62d53f6cf6b (Handshake.kt, ProtocolHandshake.kt,
//! CarLifeSession.kt). The greeting precedes both HU_INFO and the channel ID.

use super::{Event, Session};
use anyhow::{ensure, Context, Result};
use openlife_proto::{auth, frame, proto, service::*, transport::Sender};
use std::time::Duration;
use tokio::time::Instant;

const MODULE_DELAY: Duration = Duration::from_millis(500);

impl<W: Sender> Session<'_, W> {
    pub(super) async fn greet(&mut self, body: &[u8]) -> Result<()> {
        let Some(version) = proto::checked_protocol_version(body) else {
            tracing::warn!("carlife.handshake.invalid_version");
            return Ok(());
        };
        if let Some(current) = self.car_version {
            if current != version {
                tracing::warn!(?current, ?version, "carlife.handshake.conflicting_version");
            }
            return Ok(());
        }

        let info = self.identity.encode();
        ensure!(
            info.len() <= frame::max_body(frame::CMD) as usize,
            "MD_INFO exceeds command channel limit"
        );
        self.send(
            MATCH_STATUS,
            &proto::protocol_version_match_status(proto::MATCH),
        )
        .await?;
        self.send(FOREGROUND, &[]).await?;
        self.send(SCREEN_ON, &[]).await?;
        if self
            .feeds
            .as_ref()
            .expect("live session owns its feeds")
            .audio
            .is_some()
        {
            // An independent VR writer may otherwise overtake the CMD queue.
            self.writer
                .send_confirmed(frame::Chunk {
                    channel: frame::CMD,
                    body: frame::encode(frame::CMD, MD_INFO, 0, &info),
                })
                .await
                .context("write MD_INFO")?;
        } else {
            self.send(MD_INFO, &info).await?;
        }

        self.car_version = Some(version);
        self.modules_due = Some(Instant::now() + MODULE_DELAY);
        self.status.with(|s| {
            s.carlife.protocol = Some(version);
            s.carlife.session_up = true;
        });
        tracing::info!(?version, "carlife.session_up");
        self.ports.delegate.session(true);
        Ok(())
    }

    pub(super) async fn initial_modules(&mut self) -> Result<()> {
        // Navigation commands stay gated until this write completes. Audio and
        // microphone controls can already have changed during the delay.
        let states = [
            (proto::PHONE_MODULE, proto::MODULE_IDLE),
            (proto::NAVI_MODULE, proto::NAVI_IDLE),
            (proto::MUSIC_MODULE, i32::from(self.media_format.is_some())),
            (proto::VR_MODULE, self.vr_module),
            (6, 0),
            (8, 0),
            (9, 0),
        ];
        let (major, _) = self
            .car_version
            .expect("module timer follows version match");
        let count = if major >= 2 { 7 } else { 5 };
        self.send(MODULE_STATUS, &proto::module_statuses(&states[..count]))
            .await?;
        self.modules_due = None;
        self.navigation.ready();
        if self.navigation.enabled() {
            self.ports.delegate.event(Event::NavigationReady);
        }
        Ok(())
    }

    pub(super) async fn answer_statistics(&mut self, channel: &str) -> Result<()> {
        // Preserve the host's channel verdict independently of phone verification.
        let legal = auth::channel_is_legal(channel);
        self.status.with(|s| s.carlife.channel_legal = Some(legal));
        tracing::info!(channel, legal, "carlife.channel_check");
        self.send(MD_AUTHEN_RESULT, &proto::authen_result(legal))
            .await?;
        self.send(FEATURE_CONFIG_REQUEST, &[]).await?;
        self.send(CAR_DATA_SUBSCRIBE, &[]).await
    }

    pub(super) async fn answer(&mut self, body: &[u8]) -> Result<()> {
        let request = proto::decode_authen_request(body);
        self.status.with(|s| {
            s.carlife.challenge = request.map(str::to_owned);
            s.carlife.challenge_answered = Some(false);
            s.carlife.accepted = None;
        });
        let Some(text) = request else {
            tracing::warn!("carlife.auth.invalid_request reason=missing_or_invalid_field");
            return Ok(());
        };
        let value = match auth::parse_challenge(text) {
            Ok(auth::Challenge::Md5V2 { nonce }) => auth::answer_md5_v2(&self.identity, nonce),
            Ok(auth::Challenge::Rsa { text }) => {
                let Some(signer) = self.auth.as_ref() else {
                    tracing::debug!("carlife.auth.challenge_unanswered reason=no_rsa_key");
                    return Ok(());
                };
                let Some(answer) = signer.answer(text) else {
                    // Signer reports the signing failure.
                    return Ok(());
                };
                answer
            }
            Err(error) => {
                tracing::warn!(?error, "carlife.auth.invalid_challenge");
                return Ok(());
            }
        };
        self.send(MD_AUTHEN_RESPONSE, &proto::authen_response(&value))
            .await?;
        self.status
            .with(|s| s.carlife.challenge_answered = Some(true));
        Ok(())
    }
}

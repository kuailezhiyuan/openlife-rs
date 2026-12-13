//! Default opening sequence from 0x5e/cp2cl f73ed161, with the same
//! advertised identity for RSA and UTF-8 v2 challenge handling.
use super::{Session, SessionEvent};
use anyhow::{ensure, Result};
use openlife_proto::{auth, frame, proto, service::*, transport::Sender};
use std::time::Duration;
use tokio::time::Instant;

/// Handshake inputs are independent of the order in which the HU identifies
/// itself and supplies its channel. The host never handles signing keys here.
#[derive(Debug, Clone, Copy)]
pub enum HandshakeEvent<'a> {
    Version {
        body: &'a [u8],
        previous: Option<(i32, i32)>,
    },
    HuInfo {
        version: Option<(i32, i32)>,
    },
    Statistics {
        online: bool,
    },
}

/// Ordered protocol writes. The session owns the transport and identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeStep {
    MatchVersion(i32, i32),
    Foreground,
    MobileInfo,
    ScreenOn,
    JudgeChannel,
    RequestFeatures,
    SubscribeVehicles,
    /// Report the four idle modules, then notify the host.
    ModulesAtRest,
    /// Notify the host now and sample the named modules when the delay expires.
    DeferredModules {
        delay: Duration,
        modules: Vec<i32>,
    },
}

impl HandshakeEvent<'_> {
    pub fn standard(self) -> Vec<HandshakeStep> {
        use HandshakeStep::*;
        match self {
            Self::Version { body, .. } => {
                let (major, minor) = proto::decode_protocol_version(body);
                vec![MatchVersion(major, minor)]
            }
            Self::HuInfo { version } => {
                let mut steps = vec![
                    Foreground,
                    MobileInfo,
                    ScreenOn,
                    JudgeChannel,
                    RequestFeatures,
                ];
                if version.is_some_and(|(major, _)| major > 2) {
                    steps.push(SubscribeVehicles);
                }
                steps.push(ModulesAtRest);
                steps
            }
            Self::Statistics { online: true } => vec![JudgeChannel],
            Self::Statistics { online: false } => Vec::new(),
        }
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn handshake(&mut self, event: HandshakeEvent<'_>) -> Result<()> {
        use HandshakeStep::*;
        for step in self.behavior.handshake(event) {
            match step {
                MatchVersion(major, minor) => {
                    let version = (major, minor);
                    self.car_version = Some(version);
                    self.status.with(|s| s.carlife.protocol = Some(version));
                    self.send(
                        MATCH_STATUS,
                        &proto::protocol_version_match_status(proto::MATCH),
                    )
                    .await?;
                }
                Foreground => self.send(FOREGROUND, &[]).await?,
                ScreenOn => self.send(SCREEN_ON, &[]).await?,
                MobileInfo => {
                    let info = self.identity.encode();
                    ensure!(
                        info.len() <= frame::max_body(frame::CMD) as usize,
                        "MD_INFO exceeds command channel limit"
                    );
                    // A retained host handle can submit VR writes on another channel.
                    if self.host_rx.is_closed() && self.host_rx.is_empty() {
                        self.send(MD_INFO, &info).await?;
                    } else {
                        self.confirm(MD_INFO, 0, &info).await?;
                    }
                }
                JudgeChannel => self.judge().await?,
                RequestFeatures => self.send(FEATURE_CONFIG_REQUEST, &[]).await?,
                SubscribeVehicles => self.send(CAR_DATA_SUBSCRIBE, &[]).await?,
                ModulesAtRest => {
                    self.send(MODULE_STATUS, &proto::modules_at_rest()).await?;
                    if !self.up {
                        self.online();
                        self.dispatch(SessionEvent::Ready).await?;
                    }
                }
                DeferredModules { delay, modules } => {
                    self.modules_due = Some((Instant::now() + delay, modules));
                    if !self.up {
                        self.online();
                    }
                }
            }
        }
        Ok(())
    }

    fn online(&mut self) {
        self.up = true;
        self.status.with(|s| s.carlife.session_up = true);
        tracing::info!(version = ?self.car_version, "carlife.session_up");
        self.ports.delegate.session(true);
    }

    pub(super) async fn initial_modules(&mut self) -> Result<()> {
        let (_, modules) = self.modules_due.take().expect("scheduled module report");
        let states: Vec<_> = modules
            .into_iter()
            .map(|id| {
                let state = match id {
                    proto::MUSIC_MODULE => i32::from(self.media_format.is_some()),
                    proto::VR_MODULE => self.vr_module,
                    _ => proto::MODULE_IDLE,
                };
                (id, state)
            })
            .collect();
        self.send(MODULE_STATUS, &proto::module_statuses(&states))
            .await
    }

    async fn judge(&mut self) -> Result<()> {
        let Some(channel) = self.car_channel.as_deref() else {
            return Ok(());
        };
        let legal = auth::channel_is_legal(channel);
        self.status.with(|s| s.carlife.channel_legal = Some(legal));
        tracing::info!(channel, legal, "carlife.channel_check");
        self.send(MD_AUTHEN_RESULT, &proto::authen_result(legal))
            .await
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

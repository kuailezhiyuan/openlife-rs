//! CarLife phone greeting from 5e80069, based on the wire behavior of
//! YegorkaPomidorka/headswap c531d54507fc512badfcce82034ef62d53f6cf6b.
//! Neither HU_INFO nor a channel ID is required to start the session.
use super::behavior::SessionEvent;
use super::Session;
use anyhow::{ensure, Context, Result};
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
            Self::Version { body, previous } => {
                let Some(version @ (major, minor)) = proto::checked_protocol_version(body) else {
                    tracing::warn!("carlife.handshake.invalid_version");
                    return Vec::new();
                };
                if let Some(current) = previous {
                    if current != version {
                        tracing::warn!(?current, ?version, "carlife.handshake.conflicting_version");
                    }
                    return Vec::new();
                }
                let mut modules = vec![
                    proto::PHONE_MODULE,
                    proto::NAVI_MODULE,
                    proto::MUSIC_MODULE,
                    proto::VR_MODULE,
                    6,
                ];
                if major >= 2 {
                    modules.extend([8, 9]);
                }
                vec![
                    MatchVersion(major, minor),
                    Foreground,
                    ScreenOn,
                    MobileInfo,
                    DeferredModules {
                        delay: Duration::from_millis(500),
                        modules,
                    },
                ]
            }
            Self::HuInfo { .. } => Vec::new(),
            Self::Statistics { .. } => vec![JudgeChannel, RequestFeatures, SubscribeVehicles],
        }
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn handshake(&mut self, event: HandshakeEvent<'_>) -> Result<()> {
        let steps = self.behavior.handshake(event);
        self.run_handshake(steps.into_iter()).await
    }

    pub(super) async fn run_handshake(
        &mut self,
        mut steps: std::vec::IntoIter<HandshakeStep>,
    ) -> Result<()> {
        use HandshakeStep::*;
        // Validate the identity before writing any part of the greeting.
        let info = if steps.as_slice().contains(&MobileInfo) {
            let bytes = self.identity.encode();
            ensure!(
                bytes.len() <= frame::max_body(frame::CMD) as usize,
                "MD_INFO exceeds command channel limit"
            );
            bytes
        } else {
            Vec::new()
        };
        while let Some(step) = steps.next() {
            match step {
                MatchVersion(major, minor) => {
                    self.car_version = Some((major, minor));
                    self.send(
                        MATCH_STATUS,
                        &proto::protocol_version_match_status(proto::MATCH),
                    )
                    .await?;
                }
                Foreground => self.send(FOREGROUND, &[]).await?,
                ScreenOn => self.send(SCREEN_ON, &[]).await?,
                MobileInfo => {
                    // A retained host handle can submit VR writes on another channel.
                    if self.host_rx.is_closed() && self.host_rx.is_empty() {
                        self.send(MD_INFO, &info).await?;
                    } else {
                        ensure!(self.writes.greeting.is_none(), "overlapping MD_INFO writes");
                        if let Some(done) = self
                            .writer
                            .start_confirmed(frame::Chunk {
                                channel: frame::CMD,
                                body: frame::encode(frame::CMD, MD_INFO, 0, &info),
                            })
                            .await
                            .with_context(|| format!("submit write {MD_INFO:#010x}"))?
                            .into_pending()
                        {
                            self.writes.greeting =
                                Some(super::writes::Pending::new(MD_INFO, done, steps));
                            return Ok(());
                        }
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
        self.status.with(|s| {
            s.carlife.protocol = self.car_version;
            s.carlife.session_up = true;
        });
        tracing::info!(version = ?self.car_version, "carlife.session_up");
        self.ports.delegate.session(true);
    }

    pub(super) async fn initial_modules(&mut self) -> Result<()> {
        let (_, modules) = self.modules_due.take().expect("scheduled module report");
        let states: Vec<_> = modules
            .into_iter()
            .map(|id| {
                let state = match id {
                    proto::MUSIC_MODULE => {
                        i32::from(self.behavior.carlife_music() && self.media_format.is_some())
                    }
                    proto::VR_MODULE => self.vr_module,
                    proto::NAVI_MODULE => self.navi_module,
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

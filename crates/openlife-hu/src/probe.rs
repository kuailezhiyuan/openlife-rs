//! Automatic CarLife protocol dialect probing across reconnect rounds.
//!
//! Adapted from `fw867/hypercar`'s `protocol_selection` state machine: probes
//! start with encrypted 4.1, preserve the active dialect across transient
//! transport/video startup errors, and fall back to plaintext 3.0 / 3.2 /
//! standard 4.2 on version rejection or command-channel handshake failures.

use crate::HandshakeDialect;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;

const CONFIRMED_PLAIN32_STARTUP_LIMIT: u8 = 3;
pub const PLAIN_RECOVERY_BACKOFF: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeEvidence {
    pub authentication: bool,
    pub started: bool,
    pub version_matched: bool,
    pub version_rejected: bool,
    pub video_sync: bool,
}

/// Per-round handshake observations recorded by `Session` without locking.
#[derive(Debug, Default)]
pub struct ProbeProgress {
    pub authentication: AtomicBool,
    pub started: AtomicBool,
    pub version_matched: AtomicBool,
    pub version_rejected: AtomicBool,
    pub video_sync: AtomicBool,
}

impl ProbeProgress {
    pub fn reset(&self) {
        self.authentication.store(false, Ordering::Relaxed);
        self.started.store(false, Ordering::Relaxed);
        self.version_matched.store(false, Ordering::Relaxed);
        self.version_rejected.store(false, Ordering::Relaxed);
        self.video_sync.store(false, Ordering::Relaxed);
    }

    pub fn evidence(&self) -> ProbeEvidence {
        ProbeEvidence {
            authentication: self.authentication.load(Ordering::Relaxed),
            started: self.started.load(Ordering::Relaxed),
            version_matched: self.version_matched.load(Ordering::Relaxed),
            version_rejected: self.version_rejected.load(Ordering::Relaxed),
            video_sync: self.video_sync.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundEnd {
    Command,
    Transport,
    VideoStartup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeAction {
    Retry { delay: Duration, switched: bool },
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeStage {
    Probing,
    PlainConfirmed,
    AfterPlain32 {
        recheck: HandshakeDialect,
        on_exhaustion: HandshakeDialect,
    },
    RecheckingPlain {
        on_exhaustion: HandshakeDialect,
    },
    Plain32Backoff {
        recheck: Option<HandshakeDialect>,
        until: Instant,
    },
    RestartProbe,
    ExhaustedAfterPlain32 {
        retry_at: Instant,
    },
    EncryptedHandshake,
    Exhausted,
}

pub struct DialectSelection {
    automatic: bool,
    current: HandshakeDialect,
    stage: ProbeStage,
    plain_30_failures: u8,
    plain_30_matched: bool,
    confirmed_plain_32_failures: u8,
    delayed_recovery_used: bool,
    missed_restart_recovery_used: bool,
}

impl DialectSelection {
    pub fn new(automatic: bool, initial: HandshakeDialect) -> Self {
        Self {
            automatic,
            current: if automatic {
                HandshakeDialect::CarWithEncrypted41
            } else {
                initial
            },
            stage: ProbeStage::Probing,
            plain_30_failures: 0,
            plain_30_matched: false,
            confirmed_plain_32_failures: 0,
            delayed_recovery_used: false,
            missed_restart_recovery_used: false,
        }
    }

    pub fn current(&self) -> HandshakeDialect {
        self.current
    }

    pub fn version(&self) -> (i32, i32) {
        match self.current {
            HandshakeDialect::CarWithEncrypted41 => (4, 1),
            HandshakeDialect::SystemPlain30 => (3, 0),
            HandshakeDialect::SystemPlain32 => (3, 2),
            HandshakeDialect::Standard => (4, 2),
        }
    }

    pub fn content_encryption(&self) -> bool {
        self.current == HandshakeDialect::CarWithEncrypted41
    }

    pub fn reconnect_delay(&self) -> Duration {
        self.reconnect_delay_at(Instant::now())
    }

    pub fn reconnect_delay_at(&self, now: Instant) -> Duration {
        let normal = Duration::from_secs(1);
        match self.stage {
            ProbeStage::Plain32Backoff { until, .. } => {
                until.saturating_duration_since(now).max(normal)
            }
            ProbeStage::ExhaustedAfterPlain32 { .. } => PLAIN_RECOVERY_BACKOFF,
            _ => normal,
        }
    }

    pub fn command_listener_unavailable(&mut self) {
        self.command_listener_unavailable_at(Instant::now());
    }

    pub fn command_listener_unavailable_at(&mut self, now: Instant) {
        if matches!(
            self.stage,
            ProbeStage::AfterPlain32 { .. }
                | ProbeStage::RecheckingPlain { .. }
                | ProbeStage::Plain32Backoff {
                    recheck: Some(_),
                    ..
                }
                | ProbeStage::RestartProbe
                | ProbeStage::ExhaustedAfterPlain32 { .. }
        ) {
            self.delayed_recovery_used = false;
            self.missed_restart_recovery_used = false;
            let until = now + PLAIN_RECOVERY_BACKOFF;
            self.select(
                HandshakeDialect::CarWithEncrypted41,
                ProbeStage::Plain32Backoff {
                    recheck: None,
                    until,
                },
            );
        }
    }

    /// Evaluate the outcome of a round and decide whether to retry (and with
    /// which dialect) or stop probing.
    pub fn on_round_ended(&mut self, evidence: ProbeEvidence, cause: RoundEnd) -> ProbeAction {
        self.on_round_ended_at(evidence, cause, Instant::now())
    }

    pub fn on_round_ended_at(
        &mut self,
        evidence: ProbeEvidence,
        cause: RoundEnd,
        now: Instant,
    ) -> ProbeAction {
        if !self.automatic {
            return ProbeAction::Stop;
        }
        let prev = self.current;
        let changed = self.round_ended_at(evidence, cause, now);
        if self.stage == ProbeStage::Exhausted {
            return ProbeAction::Stop;
        }
        if !changed
            && cause == RoundEnd::Command
            && !evidence.video_sync
            && matches!(
                self.stage,
                ProbeStage::Exhausted | ProbeStage::ExhaustedAfterPlain32 { .. }
            )
        {
            return ProbeAction::Stop;
        }
        ProbeAction::Retry {
            delay: self.reconnect_delay_at(now),
            switched: prev != self.current || changed,
        }
    }

    pub fn round_ended(&mut self, evidence: ProbeEvidence, cause: RoundEnd) -> bool {
        self.round_ended_at(evidence, cause, Instant::now())
    }

    pub fn round_ended_at(
        &mut self,
        evidence: ProbeEvidence,
        cause: RoundEnd,
        now: Instant,
    ) -> bool {
        if !self.automatic {
            return false;
        }
        if evidence.authentication {
            return self.select(
                HandshakeDialect::CarWithEncrypted41,
                ProbeStage::EncryptedHandshake,
            );
        }

        if self.current == HandshakeDialect::CarWithEncrypted41 {
            if !evidence.version_rejected && cause != RoundEnd::Command {
                return false;
            }
            return match self.stage {
                ProbeStage::Probing => {
                    self.select(HandshakeDialect::SystemPlain30, ProbeStage::Probing)
                }
                ProbeStage::AfterPlain32 {
                    recheck,
                    on_exhaustion,
                } => self.recheck_plain(recheck, on_exhaustion),
                ProbeStage::Plain32Backoff { recheck, until } if now >= until => match recheck {
                    Some(dialect) => {
                        self.delayed_recovery_used = true;
                        self.recheck_plain(dialect, dialect)
                    }
                    None => self.begin_restart_probe(),
                },
                ProbeStage::ExhaustedAfterPlain32 { retry_at }
                    if evidence.version_rejected
                        && !self.missed_restart_recovery_used
                        && now >= retry_at =>
                {
                    self.missed_restart_recovery_used = true;
                    self.begin_restart_probe()
                }
                _ => false,
            };
        }

        if evidence.video_sync {
            self.stage = ProbeStage::PlainConfirmed;
            self.confirmed_plain_32_failures = 0;
            self.delayed_recovery_used = false;
            self.missed_restart_recovery_used = false;
        }

        if evidence.version_rejected {
            if self.stage == ProbeStage::RestartProbe {
                if self.current == HandshakeDialect::SystemPlain30 {
                    return self.select(HandshakeDialect::SystemPlain32, ProbeStage::RestartProbe);
                }
                if self.current == HandshakeDialect::SystemPlain32 {
                    return self.select(HandshakeDialect::Standard, ProbeStage::RestartProbe);
                }
                return self.exhaust_after_plain32(HandshakeDialect::SystemPlain32, true, now);
            }
            if self.current == HandshakeDialect::Standard {
                return self.fall_back_from_plain32(
                    HandshakeDialect::SystemPlain30,
                    HandshakeDialect::Standard,
                    now,
                );
            }
            if self.current == HandshakeDialect::SystemPlain32 {
                if self.stage == ProbeStage::Probing {
                    return self.select(HandshakeDialect::Standard, ProbeStage::Probing);
                }
                return self.fall_back_from_plain32(
                    HandshakeDialect::SystemPlain30,
                    HandshakeDialect::SystemPlain30,
                    now,
                );
            }
            if self.stage == ProbeStage::Probing {
                return self.select(HandshakeDialect::SystemPlain32, ProbeStage::Probing);
            }
            return self.exhaust_plain30(true, now);
        }

        if self.current == HandshakeDialect::SystemPlain30 {
            self.plain_30_matched |= evidence.version_matched;
        }

        if cause == RoundEnd::Transport
            || evidence.video_sync
            || matches!(self.stage, ProbeStage::ExhaustedAfterPlain32 { .. })
        {
            return false;
        }

        if self.stage == ProbeStage::PlainConfirmed {
            if self.current != HandshakeDialect::SystemPlain32 {
                return false;
            }
            self.confirmed_plain_32_failures += 1;
            if self.confirmed_plain_32_failures < CONFIRMED_PLAIN32_STARTUP_LIMIT {
                return false;
            }
            return self.fall_back_from_plain32(
                HandshakeDialect::SystemPlain30,
                HandshakeDialect::SystemPlain32,
                now,
            );
        }

        if self.current == HandshakeDialect::Standard {
            return self.select(HandshakeDialect::CarWithEncrypted41, ProbeStage::Exhausted);
        }

        if self.current == HandshakeDialect::SystemPlain32 {
            if self.stage == ProbeStage::Probing {
                return self.select(HandshakeDialect::Standard, ProbeStage::Probing);
            }
            if self.stage == ProbeStage::RestartProbe {
                return self.exhaust_after_plain32(HandshakeDialect::SystemPlain32, false, now);
            }
            return self.fall_back_from_plain32(
                HandshakeDialect::SystemPlain32,
                HandshakeDialect::SystemPlain32,
                now,
            );
        }

        self.plain_30_failures += 1;
        if self.plain_30_failures < 3 {
            return false;
        }
        if self.stage == ProbeStage::RestartProbe {
            return self.select(HandshakeDialect::SystemPlain32, ProbeStage::RestartProbe);
        }
        if self.stage == ProbeStage::Probing {
            return self.select(HandshakeDialect::SystemPlain32, ProbeStage::Probing);
        }
        self.exhaust_plain30(false, now)
    }

    fn begin_restart_probe(&mut self) -> bool {
        self.plain_30_failures = 0;
        self.plain_30_matched = false;
        self.delayed_recovery_used = true;
        self.select(HandshakeDialect::SystemPlain30, ProbeStage::RestartProbe)
    }

    fn recheck_plain(
        &mut self,
        dialect: HandshakeDialect,
        on_exhaustion: HandshakeDialect,
    ) -> bool {
        self.plain_30_failures = 0;
        self.plain_30_matched = false;
        self.select(dialect, ProbeStage::RecheckingPlain { on_exhaustion })
    }

    fn exhaust_plain30(&mut self, rejected: bool, now: Instant) -> bool {
        match self.stage {
            ProbeStage::RecheckingPlain { on_exhaustion } => {
                self.exhaust_after_plain32(on_exhaustion, rejected, now)
            }
            ProbeStage::ExhaustedAfterPlain32 { .. } => {
                self.exhaust_after_plain32(HandshakeDialect::SystemPlain30, rejected, now)
            }
            ProbeStage::Probing => self.select(HandshakeDialect::Standard, ProbeStage::Probing),
            _ => self.select(HandshakeDialect::CarWithEncrypted41, ProbeStage::Exhausted),
        }
    }

    fn fall_back_from_plain32(
        &mut self,
        recheck: HandshakeDialect,
        on_exhaustion: HandshakeDialect,
        now: Instant,
    ) -> bool {
        if matches!(self.stage, ProbeStage::RecheckingPlain { .. })
            && recheck == HandshakeDialect::SystemPlain32
        {
            return self.exhaust_after_plain32(on_exhaustion, false, now);
        }
        self.select(
            HandshakeDialect::CarWithEncrypted41,
            ProbeStage::AfterPlain32 {
                recheck,
                on_exhaustion,
            },
        )
    }

    fn exhaust_after_plain32(
        &mut self,
        recheck: HandshakeDialect,
        rejected: bool,
        now: Instant,
    ) -> bool {
        if self.delayed_recovery_used {
            let dialect = if rejected {
                HandshakeDialect::CarWithEncrypted41
            } else {
                self.current
            };
            let retry_at = now + PLAIN_RECOVERY_BACKOFF;
            return self.select(dialect, ProbeStage::ExhaustedAfterPlain32 { retry_at });
        }
        let until = now + PLAIN_RECOVERY_BACKOFF;
        self.select(
            HandshakeDialect::CarWithEncrypted41,
            ProbeStage::Plain32Backoff {
                recheck: Some(recheck),
                until,
            },
        )
    }

    fn select(&mut self, dialect: HandshakeDialect, stage: ProbeStage) -> bool {
        let changed = self.current != dialect;
        self.stage = stage;
        self.current = dialect;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HandshakeDialect::*;

    fn version_rejection() -> ProbeEvidence {
        ProbeEvidence {
            version_rejected: true,
            ..Default::default()
        }
    }

    #[test]
    fn neutral_round_failures_preserve_candidate_and_budget() {
        let mut choice = DialectSelection::new(true, Standard);
        for _ in 0..4 {
            assert!(!choice.round_ended(ProbeEvidence::default(), RoundEnd::Transport));
            assert!(!choice.round_ended(ProbeEvidence::default(), RoundEnd::VideoStartup));
        }
        assert_eq!(choice.current(), CarWithEncrypted41);
        assert!(choice.round_ended(ProbeEvidence::default(), RoundEnd::Command));
        assert_eq!(choice.current(), SystemPlain30);
    }

    #[test]
    fn auto_trials_fall_back_from_41_to_30_32_and_standard_42() {
        let mut choice = DialectSelection::new(true, Standard);
        assert_eq!(choice.current(), CarWithEncrypted41);
        assert_eq!(choice.version(), (4, 1));
        assert!(choice.content_encryption());

        assert!(choice.round_ended(version_rejection(), RoundEnd::Command));
        assert_eq!(choice.current(), SystemPlain30);
        assert_eq!(choice.version(), (3, 0));
        assert!(!choice.content_encryption());

        assert!(choice.round_ended(version_rejection(), RoundEnd::Command));
        assert_eq!(choice.current(), SystemPlain32);
        assert_eq!(choice.version(), (3, 2));

        assert!(choice.round_ended(version_rejection(), RoundEnd::Command));
        assert_eq!(choice.current(), HandshakeDialect::Standard);
        assert_eq!(choice.version(), (4, 2));
    }

    #[test]
    fn authenticated_rounds_lock_into_encrypted_41() {
        let mut choice = DialectSelection::new(true, Standard);
        assert!(choice.round_ended(ProbeEvidence::default(), RoundEnd::Command));
        assert_eq!(choice.current(), SystemPlain30);

        assert!(choice.round_ended(
            ProbeEvidence {
                authentication: true,
                ..version_rejection()
            },
            RoundEnd::Command,
        ));
        assert_eq!(choice.current(), CarWithEncrypted41);
        assert!(!choice.round_ended(ProbeEvidence::default(), RoundEnd::Command));
    }

    #[test]
    fn fixed_mode_stops_on_first_failure() {
        let mut choice = DialectSelection::new(false, SystemPlain32);
        assert_eq!(choice.current(), SystemPlain32);
        assert_eq!(
            choice.on_round_ended(version_rejection(), RoundEnd::Command),
            ProbeAction::Stop
        );
    }

    #[test]
    fn backoff_and_restart_probe_recover_after_delay() {
        let t0 = Instant::now();
        let mut choice = DialectSelection::new(true, Standard);

        // Confirm Plain32, then hit 3 startup failures -> AfterPlain32 (CarWithEncrypted41).
        assert!(choice.round_ended_at(version_rejection(), RoundEnd::Command, t0));
        assert!(choice.round_ended_at(version_rejection(), RoundEnd::Command, t0));
        assert_eq!(choice.current(), SystemPlain32);
        assert!(!choice.round_ended_at(
            ProbeEvidence {
                video_sync: true,
                ..Default::default()
            },
            RoundEnd::VideoStartup,
            t0
        ));
        for _ in 0..2 {
            assert!(!choice.round_ended_at(ProbeEvidence::default(), RoundEnd::Command, t0));
        }
        assert!(choice.round_ended_at(ProbeEvidence::default(), RoundEnd::Command, t0));
        assert_eq!(choice.current(), CarWithEncrypted41);

        // Listener unavailable -> Plain32Backoff for 15s, then RestartProbe on SystemPlain30.
        choice.command_listener_unavailable_at(t0);
        assert_eq!(choice.reconnect_delay_at(t0), PLAIN_RECOVERY_BACKOFF);
        assert!(!choice.round_ended_at(
            version_rejection(),
            RoundEnd::Command,
            t0 + Duration::from_secs(5),
        ));
        assert!(choice.round_ended_at(
            version_rejection(),
            RoundEnd::Command,
            t0 + PLAIN_RECOVERY_BACKOFF,
        ));
        assert_eq!(choice.current(), SystemPlain30);

        // Version rejection during RestartProbe advances to SystemPlain32.
        assert!(choice.round_ended_at(
            version_rejection(),
            RoundEnd::Command,
            t0 + PLAIN_RECOVERY_BACKOFF,
        ));
        assert_eq!(choice.current(), SystemPlain32);
    }

    #[test]
    fn plain30_unmatched_failures_advance_to_plain32_and_standard() {
        let mut choice = DialectSelection::new(true, Standard);
        assert!(choice.round_ended(ProbeEvidence::default(), RoundEnd::Command));
        assert_eq!(choice.current(), SystemPlain30);

        for _ in 0..2 {
            assert!(!choice.round_ended(ProbeEvidence::default(), RoundEnd::Command));
            assert_eq!(choice.current(), SystemPlain30);
        }
        assert!(choice.round_ended(ProbeEvidence::default(), RoundEnd::Command));
        assert_eq!(choice.current(), SystemPlain32);

        assert!(choice.round_ended(ProbeEvidence::default(), RoundEnd::Command));
        assert_eq!(choice.current(), Standard);
    }
}

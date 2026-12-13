//! HU subscriptions to phone data. Vehicle data has the opposite direction
//! and a separate command family.
use super::{listed, Event, Result, Sender, Session};
use crate::{
    link::Subscriptions,
    service::*,
    subscription::{self, MEDIA, TURN_BY_TURN},
    NextTurn,
};
use tokio::sync::broadcast;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Unavailable,
    Available,
    Active,
}

impl Status {
    fn new(enabled: bool) -> Self {
        if enabled {
            Self::Available
        } else {
            Self::Unavailable
        }
    }
    fn apply(&mut self, service: u32) {
        use Status::*;
        match (*self, service) {
            (Available, HU_DATA_SUBSCRIBE_START) => *self = Active,
            (Active, HU_DATA_SUBSCRIBE_STOP) => *self = Available,
            _ => {}
        }
    }
}

pub(super) struct State {
    navigation: Status,
    media: Status,
    turn: Option<broadcast::Receiver<NextTurn>>,
}

impl State {
    pub(super) fn new(opts: Subscriptions) -> Self {
        Self {
            navigation: Status::new(opts.navigation),
            media: Status::new(opts.media),
            turn: None,
        }
    }

    pub(super) async fn next_turn(&mut self) -> Result<NextTurn> {
        let Some(rx) = &mut self.turn else {
            return std::future::pending().await;
        };
        loop {
            match rx.recv().await {
                Ok(turn) => return Ok(turn),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "navigation receiver lagged")
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) fn media_enabled(&self) -> bool {
        matches!(self.media, Status::Unavailable | Status::Active)
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn subscription(&mut self, service: u32, body: &[u8]) -> Result<()> {
        let Some(entries) = subscription::decode(body) else {
            tracing::warn!(service, "malformed mobile subscription");
            return Ok(());
        };
        let modules: Vec<_> = entries.iter().map(|e| e.module).collect();
        tracing::info!(
            "carlife.subscription service={}{}",
            crate::ServiceType(service),
            listed(&modules)
        );
        let was_navigation = self.subscriptions.navigation;
        let mut answer = Vec::new();
        for module in modules {
            let status = match module {
                TURN_BY_TURN => Some(&mut self.subscriptions.navigation),
                MEDIA => Some(&mut self.subscriptions.media),
                _ => None,
            };
            let supported = status.is_some_and(|state| {
                state.apply(service);
                *state != Status::Unavailable
            });
            if service == HU_DATA_SUBSCRIBE {
                answer.push((module, supported));
            }
        }
        if self.subscriptions.navigation != was_navigation {
            self.subscriptions.turn = (self.subscriptions.navigation == Status::Active)
                .then(|| self.ports.outlet.turn.subscribe());
        }
        if self.subscriptions.navigation != Status::Unavailable
            && matches!(service, HU_DATA_SUBSCRIBE_START | HU_DATA_SUBSCRIBE_STOP)
            && entries.iter().any(|entry| entry.module == TURN_BY_TURN)
        {
            let snapshot = self
                .navigation
                .update(self.subscriptions.navigation == Status::Active);
            if self.navigation.enabled() {
                self.ports
                    .delegate
                    .event(Event::NavigationSubscription(snapshot));
            }
        }
        self.ports
            .delegate
            .event(Event::Subscription { service, entries });
        if service == HU_DATA_SUBSCRIBE {
            self.send(
                DATA_SUBSCRIBE_DONE,
                &crate::proto::data_subscribe_done(&answer),
            )
            .await?;
        }
        Ok(())
    }
}

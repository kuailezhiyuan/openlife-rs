//! Independent local write confirmations. Only the session polls these
//! futures, and each lane holds at most one outstanding confirmation.
use super::audio::{AfterAudio, AudioState};
use super::behavior::{NavigationStatus, SessionAction, SessionEvent};
use super::native::WRITE_LIMIT;
use super::Session;
use crate::{frame, proto, Command};
use anyhow::{Context, Result};
use openlife_proto::service::{MEDIA_DATA, MODULE_STATUS, NEXT_TURN, VIDEO_DATA};
use openlife_proto::transport::{Sender, WriteCompletion};
use std::collections::VecDeque;
use tokio::time::Instant;

// Bound plugin output when inbound events keep arriving on a stalled lane.
const MAX_DEFERRED_ACTIONS: usize = 64;

#[derive(Default)]
pub(super) struct Writes {
    pub greeting: Option<Pending<std::vec::IntoIter<super::handshake::HandshakeStep>>>,
    pub audio: Option<Pending<AfterAudio>>,
    pub module: Option<Pending<()>>,
    pub media: Option<Pending<()>>,
    pub idr: Option<Pending<usize>>,
    actions: VecDeque<SessionAction>,
    assistant_raised_navi: bool,
}

impl Writes {
    pub fn deadline(&self) -> Option<Instant> {
        self.greeting
            .as_ref()
            .map(Pending::deadline)
            .into_iter()
            .chain(self.audio.as_ref().map(Pending::deadline))
            .chain(self.module.as_ref().map(Pending::deadline))
            .chain(self.media.as_ref().map(Pending::deadline))
            .chain(self.idr.as_ref().map(Pending::deadline))
            .min()
    }
    fn enqueue(&mut self, action: SessionAction, module_busy: bool) -> Result<()> {
        if matches!(action, SessionAction::SendNextTurn(_)) {
            let barrier = self
                .actions
                .iter()
                .rposition(|queued| matches!(queued, SessionAction::SetNaviModule(_)))
                .map_or(0, |idx| idx + 1);
            let mut idx = 0;
            self.actions.retain(|queued| {
                let keep = idx < barrier || !matches!(queued, SessionAction::SendNextTurn(_));
                idx += 1;
                keep
            });
        }
        if module_busy {
            anyhow::ensure!(
                self.actions.len() < MAX_DEFERRED_ACTIONS,
                "navigation module write stalled with too many pending behavior actions"
            );
        }
        self.actions.push_back(action);
        Ok(())
    }
}

pub(super) struct Pending<T> {
    service: u32,
    deadline: Instant,
    completion: WriteCompletion,
    after: T,
}

impl Pending<()> {
    pub fn media(completion: WriteCompletion) -> Self {
        Self::new(MEDIA_DATA, completion, ())
    }
}

impl Pending<usize> {
    pub fn idr(completion: WriteCompletion, generation: usize) -> Self {
        Self::new(VIDEO_DATA, completion, generation)
    }
}

impl<T> Pending<T> {
    pub fn new(service: u32, completion: WriteCompletion, after: T) -> Self {
        Self {
            service,
            deadline: Instant::now() + WRITE_LIMIT,
            completion,
            after,
        }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    // Keep the waiter in its slot if another select branch wins.
    pub async fn finish(slot: &mut Option<Self>) -> Result<T> {
        let Some(write) = slot else {
            return std::future::pending().await;
        };
        write
            .completion
            .as_mut()
            .await
            .with_context(|| format!("confirm write {:#010x}", write.service))?;
        Ok(slot.take().unwrap().after)
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn submit_confirmed(
        &mut self,
        service: u32,
        timestamp: u32,
        body: &[u8],
    ) -> Result<openlife_proto::transport::WriteStart> {
        let channel = service >> 16;
        self.writer
            .start_confirmed(frame::Chunk {
                channel,
                body: frame::encode(channel, service, timestamp, body),
            })
            .await
            .with_context(|| format!("submit write {service:#010x}"))
    }

    pub(super) async fn start_write<T>(
        &mut self,
        service: u32,
        timestamp: u32,
        body: &[u8],
        after: T,
    ) -> Result<Option<Pending<T>>> {
        Ok(self
            .submit_confirmed(service, timestamp, body)
            .await?
            .into_pending()
            .map(|done| Pending::new(service, done, after)))
    }

    /// Run the synchronous decision first, then complete its actions in order.
    pub(super) async fn dispatch(&mut self, event: SessionEvent) -> Result<()> {
        if matches!(event, SessionEvent::TbtSubscription(false)) {
            // A later START must not revive a turn held behind a module write.
            self.writes
                .actions
                .retain(|action| !matches!(action, SessionAction::SendNextTurn(_)));
        }
        // Any Ch4 prompt always emits EmitTtsInit right behind any NAVI write
        // from this event; behaviors cannot park Prompt::Waiting on a Tick.
        let is_tts_starting = matches!(event, SessionEvent::TtsStarting);
        let is_tts_ended = matches!(event, SessionEvent::TtsEnded);
        let actions = self.behavior.on_event(Instant::now().into_std(), event);
        let queues_navi = actions
            .iter()
            .any(|action| matches!(action, SessionAction::SetNaviModule(_)));
        let independent_prompt = is_tts_starting
            && !queues_navi
            && !matches!(self.audio.state, AudioState::Assistant(_))
            && !self.behavior.tts_requires_navi();
        if is_tts_ended && self.writes.assistant_raised_navi {
            self.writes.enqueue(
                SessionAction::SetNaviModule(NavigationStatus::Idle),
                self.writes.module.is_some(),
            )?;
        }
        if actions.is_empty() && self.writes.actions.is_empty() && !is_tts_starting {
            return Ok(());
        }
        let mut saw_emit = false;
        for action in actions {
            saw_emit |= matches!(action, SessionAction::EmitTtsInit);
            match action {
                SessionAction::RequestKeyframe => self.press_keyframe().await?,
                _ if self.native.is_some() => continue,
                SessionAction::ResendNowPlaying => self.write_media().await?,
                SessionAction::EmitTtsInit if independent_prompt => {
                    self.emit_tts_init();
                }
                other => {
                    let module_busy = self.writes.module.is_some();
                    self.writes.enqueue(other, module_busy)?;
                }
            }
        }
        if is_tts_starting && !saw_emit && self.native.is_none() {
            if independent_prompt {
                self.emit_tts_init();
            } else {
                let module_busy = self.writes.module.is_some();
                self.writes
                    .enqueue(SessionAction::EmitTtsInit, module_busy)?;
            }
        }
        self.flush_actions().await
    }

    // All Ch1 MODULE_STATUS updates from writes/music/handshake share one
    // encoder and log convention; `write_navi` is the confirmed NAVI entry.
    pub(super) async fn send_module_status(&mut self, module: i32, state: i32) -> Result<()> {
        tracing::info!(
            "carlife.msg.send service_type={} cnt=1 moduleID_0={module}({}) statusID_0={state}({})",
            crate::names::ServiceType(MODULE_STATUS),
            crate::names::module(module),
            crate::names::module_state(module, state)
        );
        let body = proto::module_status(module, state);
        self.send(MODULE_STATUS, &body).await
    }

    async fn write_navi(&mut self, state: i32) -> Result<()> {
        let body = proto::module_status(proto::NAVI_MODULE, state);
        self.writes.module = self.start_write(MODULE_STATUS, 0, &body, ()).await?;
        self.navi_module = state;
        Ok(())
    }

    pub(super) async fn flush_actions(&mut self) -> Result<()> {
        while self.writes.module.is_none() {
            let Some(action) = self.writes.actions.pop_front() else {
                break;
            };
            match action {
                SessionAction::SetNaviModule(status) => {
                    let state = match status {
                        NavigationStatus::Idle => proto::NAVI_IDLE,
                        NavigationStatus::Running => proto::NAVI_RUNNING,
                        NavigationStatus::Stopped => proto::NAVI_STOP,
                    };
                    // A route can take over NAVI while a reply is playing.
                    if !self.writes.assistant_raised_navi || self.navi_module != state {
                        self.write_navi(state).await?;
                    }
                    self.writes.assistant_raised_navi = false;
                }
                SessionAction::SendNextTurn(turn) => {
                    if self.subscriptions.tbt_active() {
                        self.send(NEXT_TURN, &turn.encode()).await?;
                    }
                }
                SessionAction::RequestKeyframe => self.press_keyframe().await?,
                SessionAction::EmitTtsInit
                    if matches!(self.audio.state, AudioState::Assistant(_))
                        && self.navi_module != proto::NAVI_RUNNING =>
                {
                    self.write_navi(proto::NAVI_RUNNING).await?;
                    self.writes.assistant_raised_navi = true;
                    self.writes.actions.push_front(SessionAction::EmitTtsInit);
                }
                SessionAction::EmitTtsInit => self.emit_tts_init(),
                SessionAction::ResendNowPlaying => self.write_media().await?,
            }
        }
        Ok(())
    }

    async fn press_keyframe(&mut self) -> Result<()> {
        if let Err(error) = self.ports.input.press(Command::KeyFrame).await {
            tracing::warn!(%error, "carlife.video.keyframe_request_failed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openlife_proto::navigation::{NextTurn, TurnDetail};

    fn sample_turn(road: &str, remaining_distance: i32) -> NextTurn {
        NextTurn {
            action: 2,
            next_turn: 1,
            road_name: road.into(),
            total_distance: 1000,
            remaining_distance,
            detail: TurnDetail::TimeSeconds(10),
        }
    }

    #[test]
    fn send_next_turn_coalesces_while_module_write_is_pending() {
        let mut writes = Writes::default();
        writes
            .enqueue(
                SessionAction::SetNaviModule(NavigationStatus::Running),
                true,
            )
            .unwrap();

        for i in 0..(MAX_DEFERRED_ACTIONS + 20) {
            writes
                .enqueue(
                    SessionAction::SendNextTurn(sample_turn("Road", i as i32)),
                    true,
                )
                .unwrap();
        }

        assert_eq!(writes.actions.len(), 2);
        assert!(matches!(
            writes.actions.front(),
            Some(SessionAction::SetNaviModule(NavigationStatus::Running))
        ));
        match writes.actions.back() {
            Some(SessionAction::SendNextTurn(turn)) => {
                assert_eq!(turn.remaining_distance, (MAX_DEFERRED_ACTIONS + 19) as i32);
            }
            other => panic!("expected latest SendNextTurn, got {other:?}"),
        }
    }

    #[test]
    fn send_next_turn_coalescing_does_not_cross_set_navi_module_barrier() {
        let mut writes = Writes::default();
        writes
            .enqueue(SessionAction::SendNextTurn(sample_turn("目的地", 0)), true)
            .unwrap();
        writes
            .enqueue(
                SessionAction::SetNaviModule(NavigationStatus::Stopped),
                true,
            )
            .unwrap();
        writes
            .enqueue(
                SessionAction::SendNextTurn(sample_turn("New St", 300)),
                true,
            )
            .unwrap();
        writes
            .enqueue(
                SessionAction::SendNextTurn(sample_turn("New St", 150)),
                true,
            )
            .unwrap();

        assert_eq!(writes.actions.len(), 3);
        assert!(matches!(
            writes.actions.front(),
            Some(SessionAction::SendNextTurn(turn)) if turn.road_name == "目的地"
        ));
        assert!(matches!(
            writes.actions.get(1),
            Some(SessionAction::SetNaviModule(NavigationStatus::Stopped))
        ));
        assert!(matches!(
            writes.actions.back(),
            Some(SessionAction::SendNextTurn(turn)) if turn.road_name == "New St" && turn.remaining_distance == 150
        ));
    }
}

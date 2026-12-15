//! Independent local write confirmations. Only the session polls these
//! futures, and each lane holds at most one outstanding confirmation.
use super::{
    frame, proto, Command, Context, Instant, NavigationStatus, Result, Sender, Session,
    SessionAction, SessionEvent, WriteCompletion, MEDIA_DATA, MODULE_STATUS, NEXT_TURN, VIDEO_DATA,
};
use std::collections::VecDeque;

// Bound plugin output when inbound events keep arriving on a stalled lane.
const MAX_DEFERRED_ACTIONS: usize = 64;

#[derive(Default)]
pub(super) struct Writes {
    pub greeting: Option<Pending<std::vec::IntoIter<super::handshake::HandshakeStep>>>,
    pub audio: Option<Pending<super::audio::AfterWrite>>,
    pub audio_tail: std::vec::IntoIter<super::audio::AudioCommand>,
    pub tts_end: Option<Pending<()>>,
    pub module: Option<Pending<()>>,
    pub media: Option<Pending<()>>,
    pub idr: Option<Pending<usize>>,
    actions: VecDeque<SessionAction>,
}

pub(super) struct Pending<T> {
    service: u32,
    completion: WriteCompletion,
    after: T,
}

impl Pending<()> {
    pub fn media(completion: WriteCompletion) -> Self {
        Self {
            service: MEDIA_DATA,
            completion,
            after: (),
        }
    }
}

impl Pending<usize> {
    pub fn idr(completion: WriteCompletion, generation: usize) -> Self {
        Self {
            service: VIDEO_DATA,
            completion,
            after: generation,
        }
    }
}

impl<T> Pending<T> {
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
    pub(super) async fn start_write<T>(
        &mut self,
        service: u32,
        timestamp: u32,
        body: &[u8],
        after: T,
    ) -> Result<Pending<T>> {
        let channel = service >> 16;
        let completion = self
            .writer
            .start_confirmed(frame::Chunk {
                channel,
                body: frame::encode(channel, service, timestamp, body),
            })
            .await
            .with_context(|| format!("submit write {service:#010x}"))?;
        Ok(Pending {
            service,
            completion,
            after,
        })
    }

    /// Run the synchronous decision first, then complete its actions in order.
    pub(super) async fn dispatch(&mut self, event: SessionEvent) -> Result<()> {
        if matches!(event, SessionEvent::TbtSubscription(false)) {
            // A later START must not revive a turn held behind a module write.
            self.writes
                .actions
                .retain(|action| !matches!(action, SessionAction::SendNextTurn(_)));
        }
        let independent_prompt =
            matches!(event, SessionEvent::TtsStarting) && !self.behavior.tts_requires_navi();
        let actions = self.behavior.on_event(Instant::now().into_std(), event);
        // A shared Tick can also carry a turn waiting for a NAVI write.
        // Leading phone requests don't depend on that confirmation.
        match actions.as_slice() {
            [] => return Ok(()),
            [SessionAction::EmitTtsInit] if independent_prompt => {
                return self.emit_tts_init().await
            }
            [SessionAction::ResendNowPlaying] => return self.write_media().await,
            _ => {}
        }
        let mut actions = actions.into_iter().peekable();
        while actions
            .next_if_eq(&SessionAction::RequestKeyframe)
            .is_some()
        {
            self.press_keyframe().await?;
        }
        if self.writes.module.is_some() {
            anyhow::ensure!(
                self.writes.actions.len() + actions.len() <= MAX_DEFERRED_ACTIONS,
                "navigation module write stalled with too many pending behavior actions"
            );
        }
        self.writes.actions.extend(actions);
        self.flush_actions().await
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
                    let body = proto::module_status(proto::NAVI_MODULE, state);
                    self.writes.module = Some(self.start_write(MODULE_STATUS, 0, &body, ()).await?);
                    self.navi_module = state;
                }
                SessionAction::SendNextTurn(turn) => {
                    if self.subscriptions.tbt_active() {
                        self.send(NEXT_TURN, &turn.encode()).await?;
                    }
                }
                SessionAction::RequestKeyframe => self.press_keyframe().await?,
                SessionAction::EmitTtsInit => self.emit_tts_init().await?,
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

//! Drive one call on the existing session writer. Only a single command's
//! steps are held here. The bounded host FIFO retains subsequent PCM and End.
use super::{
    audio::{AfterWrite, AssistantCommand},
    call::{Call, CallCommand, CallMode, Step},
    proto, Prompt, Result, Sender, Session, SessionEvent, MEDIA_DATA, MEDIA_INIT, MEDIA_STOP,
    NAVI_TTS_DATA,
};
use std::collections::VecDeque;
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Calls {
    active: Option<Call>,
    steps: VecDeque<Step>,
    releasing: bool,
}

impl Calls {
    pub(super) fn owns_audio(&self) -> bool {
        self.releasing
            || self
                .active
                .as_ref()
                .is_some_and(|c| c.mode != CallMode::Muted)
    }

    pub(super) fn pending(&self) -> bool {
        self.releasing || !self.steps.is_empty()
    }
}

// A competing producer can keep sending. Discard only the bounded backlog
// from before release, then tell the host it can start a fresh stream.
fn discard<T>(rx: &mut Option<mpsc::Receiver<T>>) {
    if let Some(rx) = rx {
        for _ in 0..rx.len() {
            rx.try_recv().expect("session is the only receiver");
        }
    }
}

impl<W: Sender> Session<'_, W> {
    fn notify_call_changed(&mut self, mode: Option<CallMode>) {
        self.behavior.call_changed(mode);
        self.ports.delegate.call_changed(mode);
    }

    pub(super) async fn call_command(
        &mut self,
        command: CallCommand,
        assistant_active: &mut bool,
    ) -> Result<()> {
        match command {
            CallCommand::Start { microphone } => {
                if self.calls.active.is_some() {
                    tracing::debug!("carlife.call_start_ignored reason=already_active");
                    return Ok(());
                }
                let mode = self.behavior.call_mode();
                let (call, steps) = Call::new(mode, microphone);
                self.calls.active = Some(call);
                self.notify_call_changed(Some(mode));
                if mode == CallMode::Muted {
                    return Ok(());
                }
                // Retire the previous owner through its own termination path.
                // In particular a Siri reply owes VR_STOP before VR_IDLE.
                if std::mem::take(assistant_active) {
                    let end = self.behavior.assistant(AssistantCommand::End);
                    self.start_audio(end).await?;
                } else if self.voice_open {
                    self.start_audio(Vec::new()).await?;
                }
                if self.media_format.take().is_some() || self.media_streaming {
                    self.media_streaming = false;
                    self.calls.steps.push_back(Step::MediaStop);
                }
                self.calls.steps.extend(steps);
                self.close_navi().await?;
            }
            CallCommand::Microphone(on) => {
                if let Some(call) = &mut self.calls.active {
                    self.calls.steps.extend(call.microphone(on));
                }
            }
            CallCommand::Pcm { timestamp_ms, data } => {
                if let Some(call) = &self.calls.active {
                    self.calls.steps.extend(call.pcm(timestamp_ms, data));
                }
            }
            CallCommand::End => {
                if let Some(call) = self.calls.active.take() {
                    if call.mode == CallMode::Muted {
                        self.notify_call_changed(None);
                    } else {
                        self.calls.steps.extend(call.end());
                        self.calls.releasing = true;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn call_write(
        &mut self,
        service: u32,
        timestamp_ms: u32,
        data: &[u8],
    ) -> Result<()> {
        self.writes.audio = Some(
            self.start_write(service, timestamp_ms, data, AfterWrite::Done)
                .await?,
        );
        Ok(())
    }

    pub(super) async fn advance_call(&mut self) -> Result<()> {
        if self.writes.audio.is_some()
            || self.writes.module.is_some()
            || self.writes.media.is_some()
            || self.writes.tts_end.is_some()
            || matches!(self.prompt, Prompt::Buffered { .. } | Prompt::CallPending)
        {
            return Ok(());
        }
        // A previous prompt may have finished its deferred INIT during takeover.
        if matches!(self.prompt, Prompt::Playing { .. }) {
            return self.close_navi().await;
        }
        match self.calls.steps.pop_front() {
            Some(Step::Audio(cmd)) => self.audio_command(cmd).await?,
            Some(Step::MediaInit) => {
                self.call_write(MEDIA_INIT, 0, &proto::media_init(48_000, 2))
                    .await?
            }
            Some(Step::MediaStop) => self.call_write(MEDIA_STOP, 0, &[]).await?,
            Some(Step::MediaData { timestamp_ms, data }) => {
                self.call_write(MEDIA_DATA, timestamp_ms, &data).await?
            }
            Some(Step::TtsInit) => {
                self.prompt = Prompt::CallPending;
                self.notify_state_changed();
                self.dispatch(SessionEvent::TtsStarting).await?;
            }
            Some(Step::TtsEnd) => self.close_navi().await?,
            Some(Step::TtsData { timestamp_ms, data }) => {
                self.call_write(NAVI_TTS_DATA, timestamp_ms, &data).await?
            }
            None => {
                let feeds = self.feeds.as_mut().expect("live session owns its feeds");
                discard(&mut feeds.media);
                discard(&mut feeds.navi);
                discard(&mut feeds.voice);
                self.calls.releasing = false;
                self.notify_call_changed(None);
            }
        }
        Ok(())
    }
}

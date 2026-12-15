//! Per-turn capture and playback ownership on the host command FIFO.
use super::call::discard;
use super::voice::{AssistantCommand, AudioCommand, VrStatus};
use super::{Prompt, Session};
use crate::frame;
use anyhow::Result;
use openlife_proto::{media::Navi, transport::Sender};

use AssistantCommand::*;
use AssistantMode::*;
use AudioCommand::*;
use VrStatus::{Idle, Running};

/// Requested playback and capture policy. Concurrent audio depends on the car.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssistantMode {
    #[default]
    VrHalfDuplex,
    VrFullDuplex,
    TtsHalfDuplex,
}

/// Selected mode and locally confirmed directions of an explicit turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssistantState {
    pub mode: AssistantMode,
    pub microphone_active: bool,
    pub reply_active: bool,
}

#[derive(Default)]
pub(super) enum Speech {
    #[default]
    Free,
    Implicit,
    Recorder,
    Turn(Turn),
    Releasing,
}

pub(super) struct Turn {
    mode: AssistantMode,
    // Keep the segment open across a TTS player idle timeout.
    reply: Option<u32>,
    duplex_running: bool,
    // Wait for the previous prompt and its NAVI transition before opening VR.
    pending_capture: Option<bool>,
    reported: Option<AssistantState>,
}

impl Speech {
    pub(super) fn owns_prompt(&self) -> bool {
        matches!(self, Self::Turn(_) | Self::Releasing)
    }

    pub(super) fn pending(&self) -> bool {
        matches!(
            self,
            Self::Releasing
                | Self::Turn(Turn {
                    pending_capture: Some(_),
                    ..
                })
        )
    }

    pub(super) fn vr_playback_written(&mut self, rate: Option<u32>) {
        if let Self::Turn(turn) = self {
            if turn.mode != TtsHalfDuplex {
                turn.reply = rate;
            }
        }
    }

    pub(super) fn tts_rate(&self) -> Option<u32> {
        match self {
            Self::Turn(turn) if turn.mode == TtsHalfDuplex => turn.reply,
            _ => None,
        }
    }
}

impl Turn {
    // CatPlay's duplex recorder and player share one Ch1 report per turn.
    fn duplex(&mut self, command: AssistantCommand, recording: bool) -> Vec<AudioCommand> {
        let mut writes = Vec::new();
        if !self.duplex_running && matches!(command, Listen | Reply) {
            self.duplex_running = true;
            writes.push(ReportVrModule(Running));
        }
        match command {
            Listen if !recording => writes.push(MicStart),
            Microphone(false) if recording => writes.push(MicEnd),
            Reply if self.reply.is_none() => {
                writes.push(VrInit {
                    rate: 16_000,
                    channels: 1,
                });
            }
            Data { timestamp_ms, data } => writes.push(VrData { timestamp_ms, data }),
            ReplyEnded | End => {
                if self.reply.is_some() {
                    writes.push(VrStop);
                }
                if command == End && self.duplex_running {
                    if recording {
                        writes.push(MicEnd);
                    }
                    writes.push(ReportVrModule(Idle));
                }
            }
            _ => {}
        }
        writes
    }
}

impl<W: Sender> Session<'_, W> {
    pub(super) async fn standalone_microphone(&mut self, on: bool) -> Result<()> {
        match (&self.speech, on) {
            (Speech::Free, true) => {
                self.speech = Speech::Recorder;
                self.start_audio(vec![ReportVrModule(Running), MicStart])
                    .await
            }
            (Speech::Recorder, false) => self.release_speech().await,
            _ => Ok(()),
        }
    }

    pub(super) fn voice_released(&mut self) {
        if matches!(self.speech, Speech::Recorder) {
            self.speech = Speech::Free;
        }
        self.ports.delegate.voice_released();
    }

    pub(super) async fn release_speech(&mut self) -> Result<()> {
        let writes = match &mut self.speech {
            Speech::Free => Vec::new(),
            Speech::Recorder => vec![MicEnd, ReportVrModule(Idle)],
            Speech::Implicit => {
                self.speech = Speech::Free;
                self.behavior.assistant(End)
            }
            Speech::Turn(turn) => {
                let writes = match turn.mode {
                    VrFullDuplex => turn.duplex(End, self.recording.is_some()),
                    TtsHalfDuplex if self.recording.is_none() => Vec::new(),
                    _ => self.behavior.assistant(End),
                };
                self.speech = Speech::Releasing;
                self.close_navi().await?;
                writes
            }
            Speech::Releasing => unreachable!("release holds the host FIFO"),
        };
        anyhow::ensure!(
            writes.iter().all(AudioCommand::validate),
            "invalid assistant release sequence"
        );
        self.start_audio(writes).await
    }

    pub(super) async fn assistant_command(&mut self, command: AssistantCommand) -> Result<()> {
        if let Start { mode, microphone } = command {
            if !self.speech.owns_prompt() {
                self.release_speech().await?;
                self.speech = Speech::Turn(Turn {
                    mode: mode.unwrap_or_else(|| self.behavior.assistant_mode()),
                    reply: None,
                    duplex_running: false,
                    pending_capture: Some(microphone),
                    reported: None,
                });
            }
            return Ok(());
        }
        let Speech::Turn(turn) = &mut self.speech else {
            // Existing plugins may implement just the original four intents.
            if matches!(self.speech, Speech::Recorder)
                || !matches!(command, Listen | Reply | Data { .. } | End)
            {
                return Ok(());
            }
            let ending = command == End;
            let writes = self.behavior.assistant(command);
            if writes.iter().all(AudioCommand::validate) {
                if ending {
                    self.speech = Speech::Free;
                } else if !writes.is_empty() {
                    self.speech = Speech::Implicit;
                }
                if !writes.is_empty() {
                    self.start_audio(writes).await?;
                }
            }
            return Ok(());
        };
        let recording = self.recording.is_some();
        let command = match command {
            End => return self.release_speech().await,
            Microphone(true) => Listen,
            ReplyAt { rate }
                if turn.mode != TtsHalfDuplex || rate == 0 || rate > i32::MAX as u32 =>
            {
                tracing::warn!(rate, mode = ?turn.mode, "invalid assistant reply format");
                return Ok(());
            }
            Data { .. } if turn.reply.is_none() => return Ok(()),
            Data { timestamp_ms, data } => {
                let channel = if turn.mode == TtsHalfDuplex {
                    frame::TTS
                } else {
                    frame::VR
                };
                let bytes = data.len();
                if bytes == 0
                    || bytes > frame::max_body(channel) as usize
                    || !bytes.is_multiple_of(2)
                {
                    tracing::warn!(bytes, channel, "invalid assistant PCM");
                    return Ok(());
                }
                if turn.mode == TtsHalfDuplex {
                    return self.send_navi(Navi::Pcm { timestamp_ms, data }).await;
                }
                Data { timestamp_ms, data }
            }
            other => other,
        };
        let writes = if turn.mode == VrFullDuplex {
            turn.duplex(command, recording)
        } else {
            // Pass VR direction changes straight through the profile so its
            // direct-reply and reply-to-listen sequences remain intact.
            let intent = match command {
                Listen if turn.mode == TtsHalfDuplex && turn.reply.take().is_some() => {
                    turn.pending_capture = Some(true);
                    return Ok(());
                }
                Listen => Listen,
                Microphone(false) if recording => End,
                Reply | ReplyAt { .. } if turn.reply.is_none() && turn.mode == TtsHalfDuplex => {
                    let rate = if let ReplyAt { rate } = command {
                        rate
                    } else {
                        16_000
                    };
                    if !recording {
                        turn.reply = Some(rate);
                        return Ok(());
                    }
                    let writes = self.behavior.assistant(End);
                    if writes.iter().all(AudioCommand::validate) && writes.contains(&MicEnd) {
                        turn.reply = Some(rate);
                        return self.start_audio(writes).await;
                    }
                    tracing::warn!("assistant behavior did not close capture before TTS");
                    return Ok(());
                }
                Reply if turn.reply.is_none() => Reply,
                ReplyEnded if turn.mode == TtsHalfDuplex => {
                    turn.reply = None;
                    return self.close_navi().await;
                }
                ReplyEnded if turn.reply.is_some() => End,
                Data { .. } => command,
                _ => return Ok(()),
            };
            let writes = self.behavior.assistant(intent);
            if !writes.iter().all(AudioCommand::validate) {
                return Ok(());
            }
            writes
        };
        self.start_audio(writes).await
    }

    /// Advance only after the local writes on both speech lanes have completed.
    pub(super) async fn advance_assistant(&mut self) -> Result<()> {
        if self.writes.audio.is_some()
            || self.writes.module.is_some()
            || self.writes.tts_end.is_some()
            || matches!(self.prompt, Prompt::Buffered { .. })
        {
            return Ok(());
        }
        if matches!(self.speech, Speech::Releasing) {
            let feeds = self.feeds.as_mut().expect("live session owns its feeds");
            discard(&mut feeds.navi);
            self.speech = Speech::Free;
            self.ports.delegate.assistant_changed(None);
            return Ok(());
        }
        let Speech::Turn(turn) = &mut self.speech else {
            return Ok(());
        };
        if turn.pending_capture.is_some() && matches!(self.prompt, Prompt::Playing { .. }) {
            return self.close_navi().await;
        }
        let state = AssistantState {
            mode: turn.mode,
            microphone_active: self.recording.is_some(),
            reply_active: if turn.mode == TtsHalfDuplex {
                matches!(self.prompt, Prompt::Playing { .. })
            } else {
                turn.reply.is_some()
            },
        };
        if turn.reported != Some(state) {
            turn.reported = Some(state);
            self.ports.delegate.assistant_changed(Some(state));
        }
        if turn.pending_capture.take() == Some(true) {
            self.assistant_command(Listen).await?;
        }
        Ok(())
    }
}

//! The assistant's requested directions live only in the current MD turn.
use super::audio::{Audio, AudioState, AudioStep};
use super::voice::{AssistantCommand, VrStatus::*};
use super::{Prompt, TTS_HOLD};
use crate::{frame, CallMode};
use std::collections::VecDeque;
use tokio::time::Instant;

use AssistantCommand::*;
use AssistantMode::*;
use AudioStep::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssistantMode {
    /// Alternate capture and 16 kHz playback on Ch5.
    VrHalfDuplex,
    /// Keep Ch5 capture and playback independent within the turn.
    VrFullDuplex,
    /// Alternate Ch5 capture and Ch4 playback.
    #[default]
    TtsHalfDuplex,
}

/// Snapshot supplied by the profile at the start of a call or turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioProfile {
    pub assistant: AssistantMode,
    pub call: CallMode,
}

/// Locally confirmed directions. The head unit may still mute its speakers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssistantState {
    pub mode: AssistantMode,
    pub microphone_active: bool,
    pub reply_active: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Playback {
    Idle,
    AwaitingVrPcm,
    Vr,
    // A TTS segment survives the player's idle timeout.
    Tts(u32),
}

pub(super) struct Turn {
    mode: AssistantMode,
    listening: bool,
    pub(super) finishing: bool,
    playback: Playback,
    // The previous player can drain while the next segment awaits its first PCM.
    pub(super) vr_stop_at: Option<Instant>,
}

impl Turn {
    pub fn new(mode: AssistantMode) -> Self {
        Self {
            mode,
            listening: false,
            finishing: false,
            playback: Playback::Idle,
            vr_stop_at: None,
        }
    }

    pub fn tts_rate(&self) -> Option<u32> {
        match self.playback {
            Playback::Tts(rate) => Some(rate),
            _ => None,
        }
    }

    pub fn state(&self, playing: bool) -> AssistantState {
        AssistantState {
            mode: self.mode,
            microphone_active: self.listening,
            reply_active: playing || self.playback == Playback::Vr,
        }
    }
}

impl Audio {
    pub(super) fn assistant_command(
        &mut self,
        command: AssistantCommand,
        vr_running: bool,
        prompt: &Prompt,
    ) {
        let AudioState::Assistant(turn) = &mut self.state else {
            return;
        };
        let steps = &mut self.queue;
        let mode = turn.mode;
        let (mut playing, tail_rate) = match prompt {
            Prompt::Playing { tail_rate, .. } => (true, *tail_rate),
            _ => (false, None),
        };
        let before = turn.state(playing);
        let ending = matches!(command, ReplyEnded | Finish);
        match command {
            End => return self.release(vr_running, playing),
            _ if ending => {
                turn.finishing |= command == Finish;
                match turn.playback {
                    Playback::Vr if mode == VrHalfDuplex => {
                        steps.extend([ReportVrModule(Idle), HoldVr]);
                    }
                    Playback::Tts(rate) if playing => steps.push_back(ArmTts(TTS_HOLD, Some(rate))),
                    // A previous tail can still be draining during an empty segment.
                    _ if turn.finishing && !playing && turn.vr_stop_at.is_none() => {
                        return self.release(vr_running, false);
                    }
                    Playback::Vr => steps.push_back(VrStop),
                    _ => {}
                }
                turn.playback = Playback::Idle;
            }
            // Only a turn still draining after Finish can be resumed by Start.
            Start { .. } if !turn.finishing => return,
            Start { microphone: false } => steps.push_back(AssistantChanged(Some(before))),
            Start { microphone: true } | Microphone(true) if !turn.listening => {
                if mode == VrFullDuplex {
                    if !vr_running {
                        steps.push_back(ReportVrModule(Running));
                    }
                    steps.push_back(MicStart);
                } else {
                    turn.stop_reply(playing, steps);
                    playing = false;
                    steps.extend([MicStart, ReportVrModule(Running)]);
                }
                turn.listening = true;
            }
            Microphone(false) if turn.listening => turn.stop_listening(steps),
            ReplyAt { rate } if mode != TtsHalfDuplex || rate == 0 || rate > i32::MAX as u32 => {
                tracing::warn!(rate, ?mode, "invalid assistant reply format");
                return;
            }
            Reply | ReplyAt { .. }
                if mode == TtsHalfDuplex && (!playing || tail_rate.is_some()) =>
            {
                turn.stop_listening(steps);
                let rate = if let ReplyAt { rate } = command {
                    rate
                } else {
                    16_000
                };
                turn.playback = Playback::Tts(rate);
                if let Some(previous) = tail_rate {
                    if previous == rate {
                        steps.push_back(ArmTts(TTS_HOLD, None));
                    } else {
                        steps.push_back(TtsEnd);
                        playing = false;
                    }
                }
            }
            Reply if mode == VrHalfDuplex && turn.playback == Playback::Idle => {
                turn.stop_listening(steps);
                turn.playback = Playback::AwaitingVrPcm;
            }
            Reply if mode == VrFullDuplex && turn.playback == Playback::Idle => {
                turn.start_vr(vr_running, steps);
            }
            Data { timestamp_ms, data }
                if turn.playback != Playback::Idle || tail_rate.is_some() =>
            {
                let channel = if mode == TtsHalfDuplex {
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
                    return;
                }
                if mode == TtsHalfDuplex {
                    if let Some(rate) = tail_rate {
                        turn.playback = Playback::Tts(rate);
                    }
                    if !playing {
                        steps.push_back(TtsInit);
                    }
                    steps.push_back(TtsData { timestamp_ms, data });
                    playing = true;
                } else {
                    if turn.playback == Playback::AwaitingVrPcm {
                        turn.start_vr(vr_running, steps);
                    }
                    steps.push_back(VrData { timestamp_ms, data });
                }
            }
            _ => return,
        }
        if !ending {
            turn.finishing = false;
        }
        let after = turn.state(playing);
        if before != after {
            steps.push_back(AssistantChanged(Some(after)));
        }
    }
}

impl Turn {
    fn start_vr(&mut self, vr_running: bool, steps: &mut VecDeque<AudioStep>) {
        if !vr_running {
            steps.push_back(ReportVrModule(Running));
        }
        if self.vr_stop_at.take().is_some() {
            steps.push_back(VrStop);
        }
        steps.push_back(VrInit);
        self.playback = Playback::Vr;
    }

    fn stop_listening(&mut self, steps: &mut VecDeque<AudioStep>) {
        if self.listening {
            self.listening = false;
            steps.push_back(MicEnd);
            if self.mode != VrFullDuplex {
                steps.extend([ReportVrModule(Idle), VoiceReleased]);
            }
        }
    }

    fn stop_reply(&mut self, playing: bool, steps: &mut VecDeque<AudioStep>) {
        if playing {
            steps.push_back(TtsEnd);
        } else if self.vr_stop_at.take().is_some() {
            steps.extend([VrStop, VoiceReleased]);
        } else if self.playback == Playback::Vr {
            if self.mode == VrHalfDuplex {
                steps.extend([ReportVrModule(Idle), VrStop, VoiceReleased]);
            } else {
                steps.push_back(VrStop);
            }
        }
        self.playback = Playback::Idle;
    }

    pub(super) fn interrupt_vr(&mut self, steps: &mut VecDeque<AudioStep>) {
        if self.playback == Playback::Vr {
            steps.push_back(VrStop);
            self.playback = Playback::Idle;
        }
    }

    pub fn end(mut self, vr_running: bool, playing: bool, steps: &mut VecDeque<AudioStep>) {
        let releasing_reply = self.mode == VrHalfDuplex && self.playback == Playback::Vr;
        self.stop_reply(playing, steps);
        if self.listening {
            steps.push_back(MicEnd);
        }
        if vr_running && !releasing_reply {
            steps.extend([ReportVrModule(Idle), VoiceReleased]);
        }
        // After Finish the host may already have handed off the next prompt.
        if !self.finishing {
            steps.push_back(DiscardNavi);
        }
        steps.push_back(AssistantChanged(None));
    }
}

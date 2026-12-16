//! The assistant's requested directions live only in the current MD turn.
use super::audio::AudioStep::{self, *};
use super::voice::{AssistantCommand, VrStatus::*};
use super::Prompt;
use crate::{frame, CallMode};
use std::collections::VecDeque;

use AssistantCommand::*;
use AssistantMode::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssistantMode {
    #[default]
    VrHalfDuplex,
    VrFullDuplex,
    TtsHalfDuplex,
}

/// Snapshot supplied by the profile at the start of a call or turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioProfile {
    pub assistant: AssistantMode,
    pub call: CallMode,
    pub close_mic_before_direct_reply: bool,
    pub restart_vr_before_listen: bool,
}

/// Locally confirmed directions. The head unit may still mute its speakers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssistantState {
    pub mode: AssistantMode,
    pub microphone_active: bool,
    pub reply_active: bool,
}

pub(super) struct Turn {
    profile: AudioProfile,
    listening: bool,
    // A TTS segment survives the player's idle timeout.
    rate: Option<u32>,
}

impl Turn {
    pub fn new(profile: AudioProfile) -> Self {
        Self {
            profile,
            listening: false,
            rate: None,
        }
    }

    pub fn tts_rate(&self) -> Option<u32> {
        self.rate
            .filter(|_| self.profile.assistant == TtsHalfDuplex)
    }

    pub fn state(&self, playing: bool) -> AssistantState {
        AssistantState {
            mode: self.profile.assistant,
            microphone_active: self.listening,
            reply_active: if self.profile.assistant == TtsHalfDuplex {
                playing
            } else {
                self.rate.is_some()
            },
        }
    }

    pub fn command(
        &mut self,
        command: AssistantCommand,
        vr_running: bool,
        prompt: &Prompt,
        steps: &mut VecDeque<AudioStep>,
    ) {
        let mode = self.profile.assistant;
        let playing = matches!(prompt, Prompt::Playing { .. });
        let tail_rate = match prompt {
            Prompt::Playing { tail_rate, .. } => *tail_rate,
            _ => None,
        };
        let before = self.state(playing);
        let running = ReportVrModule(Running);
        let idle = ReportVrModule(Idle);
        match command {
            Microphone(true) if !self.listening => {
                if mode == VrHalfDuplex && self.rate.take().is_some() {
                    steps.push_back(VrStop);
                    if self.profile.restart_vr_before_listen {
                        steps.extend([idle, running]);
                    }
                } else {
                    if mode == TtsHalfDuplex {
                        self.rate = None;
                        if playing {
                            steps.push_back(TtsEnd);
                        }
                    }
                    if !vr_running {
                        steps.push_back(running);
                    }
                }
                steps.push_back(MicStart);
                self.listening = true;
            }
            Microphone(false) if self.listening => {
                self.listening = false;
                steps.push_back(MicEnd);
                if mode != VrFullDuplex {
                    steps.extend([idle, VoiceReleased]);
                }
            }
            ReplyAt { rate } if mode != TtsHalfDuplex || rate == 0 || rate > i32::MAX as u32 => {
                tracing::warn!(rate, ?mode, "invalid assistant reply format");
                return;
            }
            Reply | ReplyAt { .. }
                if mode == TtsHalfDuplex && (!playing || tail_rate.is_some()) =>
            {
                if self.listening {
                    self.listening = false;
                    steps.extend([MicEnd, idle, VoiceReleased]);
                }
                let rate = if let ReplyAt { rate } = command {
                    rate
                } else {
                    16_000
                };
                self.rate = Some(rate);
                if let Some(previous) = tail_rate {
                    if previous == rate {
                        steps.push_back(HoldTts { tail_rate: None });
                        return;
                    }
                    steps.push_back(TtsEnd);
                }
            }
            Reply if self.rate.is_none() => {
                if !vr_running {
                    steps.push_back(running);
                }
                if mode == VrHalfDuplex
                    && (self.listening || self.profile.close_mic_before_direct_reply)
                {
                    steps.push_back(MicEnd);
                    self.listening = false;
                }
                self.rate = Some(16_000);
                steps.push_back(VrInit {
                    rate: 16_000,
                    channels: 1,
                });
            }
            Data { timestamp_ms, data } if self.rate.is_some() || tail_rate.is_some() => {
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
                    self.rate = self.rate.or(tail_rate);
                    if !playing {
                        steps.push_back(TtsInit);
                    }
                    steps.push_back(TtsData { timestamp_ms, data });
                    if !playing {
                        steps.push_back(AssistantChanged(Some(self.state(true))));
                    }
                } else {
                    steps.push_back(VrData { timestamp_ms, data });
                }
                return;
            }
            ReplyEnded if mode == TtsHalfDuplex => {
                if let Some(rate) = self.rate.take().filter(|_| playing) {
                    steps.push_back(HoldTts {
                        tail_rate: Some(rate),
                    });
                }
                steps.push_back(ReplyAcknowledged);
                return;
            }
            ReplyEnded if self.rate.take().is_some() => {
                steps.push_back(VrStop);
                if mode == VrHalfDuplex {
                    steps.extend([idle, VoiceReleased]);
                }
            }
            _ => return,
        }
        let after = self.state(false);
        if before != after {
            steps.push_back(AssistantChanged(Some(after)));
        }
    }

    pub fn end(self, vr_running: bool, playing: bool, steps: &mut VecDeque<AudioStep>) {
        if playing {
            steps.push_back(TtsEnd);
        } else if self.rate.is_some() && self.profile.assistant != TtsHalfDuplex {
            steps.push_back(VrStop);
        }
        if self.listening {
            steps.push_back(MicEnd);
        }
        if vr_running {
            steps.extend([ReportVrModule(Idle), VoiceReleased]);
        }
        steps.push_back(AssistantChanged(None));
    }
}

//! The assistant's requested directions live only in the current MD turn.
use super::audio::AudioStep::{self, *};
use super::voice::{AssistantCommand, VrStatus::*};
use super::Prompt;
use crate::{frame, CallMode};
use std::collections::VecDeque;
use tokio::time::Instant;

use AssistantCommand::*;
use AssistantMode::*;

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

    pub fn has_tail(&self, tts_playing: bool) -> bool {
        tts_playing
            || self.vr_stop_at.is_some()
            || (self.mode == VrHalfDuplex && self.playback == Playback::Vr)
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

    pub fn command(
        &mut self,
        command: AssistantCommand,
        vr_running: bool,
        prompt: &Prompt,
        steps: &mut VecDeque<AudioStep>,
    ) {
        let mode = self.mode;
        let playing = matches!(prompt, Prompt::Playing { .. });
        let tail_rate = match prompt {
            Prompt::Playing { tail_rate, .. } => *tail_rate,
            _ => None,
        };
        let before = self.state(playing);
        // A continuation may race the final timer. While still held, Start
        // reuses this turn. After expiry the session creates a fresh one.
        let command = match command {
            Start { microphone } if self.finishing => {
                self.finishing = false;
                if !microphone {
                    // The host needs the frozen mode even when playback is unchanged.
                    steps.push_back(AssistantChanged(Some(before)));
                    return;
                }
                Microphone(true)
            }
            other => other,
        };
        match command {
            Microphone(true) if !self.listening => {
                self.finishing = false;
                if mode == VrFullDuplex {
                    if !vr_running {
                        steps.push_back(ReportVrModule(Running));
                    }
                    steps.push_back(MicStart);
                } else {
                    self.stop_reply(playing, steps);
                    steps.extend([MicStart, ReportVrModule(Running)]);
                }
                self.listening = true;
            }
            Microphone(false) if self.listening => self.stop_listening(steps),
            ReplyAt { rate } if mode != TtsHalfDuplex || rate == 0 || rate > i32::MAX as u32 => {
                tracing::warn!(rate, ?mode, "invalid assistant reply format");
                return;
            }
            Reply | ReplyAt { .. }
                if mode == TtsHalfDuplex && (!playing || tail_rate.is_some()) =>
            {
                self.stop_listening(steps);
                let rate = if let ReplyAt { rate } = command {
                    rate
                } else {
                    16_000
                };
                self.finishing = false;
                self.playback = Playback::Tts(rate);
                if let Some(previous) = tail_rate {
                    if previous == rate {
                        steps.push_back(HoldTts { tail_rate: None });
                        return;
                    }
                    steps.push_back(TtsEnd);
                }
            }
            Reply if mode == VrHalfDuplex && self.playback == Playback::Idle => {
                self.stop_listening(steps);
                self.finishing = false;
                self.playback = Playback::AwaitingVrPcm;
            }
            Reply if mode == VrFullDuplex && self.playback == Playback::Idle => {
                self.start_vr(vr_running, steps);
            }
            Data { timestamp_ms, data }
                if self.playback != Playback::Idle || tail_rate.is_some() =>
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
                    self.finishing = false;
                    if let Some(rate) = tail_rate {
                        self.playback = Playback::Tts(rate);
                    }
                    if !playing {
                        steps.push_back(TtsInit);
                    }
                    steps.push_back(TtsData { timestamp_ms, data });
                    if !playing {
                        steps.push_back(AssistantChanged(Some(self.state(true))));
                    }
                    return;
                }
                if self.playback == Playback::AwaitingVrPcm {
                    self.start_vr(vr_running, steps);
                }
                steps.push_back(VrData { timestamp_ms, data });
            }
            ReplyEnded | Finish if mode == VrHalfDuplex => {
                self.finishing |= command == Finish;
                if self.playback == Playback::Vr {
                    steps.extend([ReportVrModule(Idle), HoldVr]);
                }
                self.playback = Playback::Idle;
            }
            ReplyEnded | Finish if mode == TtsHalfDuplex => {
                let rate = self.tts_rate();
                self.playback = Playback::Idle;
                if let Some(rate) = rate.filter(|_| playing) {
                    steps.push_back(HoldTts {
                        tail_rate: Some(rate),
                    });
                }
                self.finishing |= command == Finish;
                return;
            }
            ReplyEnded => self.stop_reply(playing, steps),
            _ => return,
        }
        let after = self.state(false);
        if before != after {
            steps.push_back(AssistantChanged(Some(after)));
        }
    }

    fn start_vr(&mut self, vr_running: bool, steps: &mut VecDeque<AudioStep>) {
        if !vr_running {
            steps.push_back(ReportVrModule(Running));
        }
        if self.vr_stop_at.take().is_some() {
            steps.push_back(VrStop);
        }
        steps.push_back(VrInit {
            rate: 16_000,
            channels: 1,
        });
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

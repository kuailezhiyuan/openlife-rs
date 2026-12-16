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
    /// Report VR idle before stopping a completed half-duplex reply.
    pub idle_before_vr_stop: bool,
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
    profile: AudioProfile,
    listening: bool,
    pub(super) finishing: bool,
    playback: Playback,
}

impl Turn {
    pub fn new(profile: AudioProfile) -> Self {
        Self {
            profile,
            listening: false,
            finishing: false,
            playback: Playback::Idle,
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
            mode: self.profile.assistant,
            microphone_active: self.listening,
            reply_active: if self.profile.assistant == TtsHalfDuplex {
                playing
            } else {
                self.playback == Playback::Vr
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
        let idle = ReportVrModule(Idle);
        // A continuation may race the final timer. While still held, Start
        // reuses this turn. After expiry the session creates a fresh one.
        let command = match command {
            Start { microphone } if self.finishing => {
                self.finishing = false;
                Microphone(microphone)
            }
            other => other,
        };
        match command {
            Microphone(true) if !self.listening => {
                self.finishing = false;
                if mode == VrHalfDuplex && self.playback != Playback::Idle {
                    self.stop_vr(steps);
                    if vr_running && self.profile.restart_vr_before_listen {
                        steps.extend([idle, ReportVrModule(Running)]);
                    }
                } else if mode == TtsHalfDuplex {
                    self.playback = Playback::Idle;
                    if playing {
                        steps.push_back(TtsEnd);
                    }
                }
                if !vr_running {
                    steps.push_back(ReportVrModule(Running));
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
                if self.listening {
                    steps.push_back(MicEnd);
                    self.listening = false;
                }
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
            ReplyEnded if self.playback != Playback::Idle => {
                self.finish_reply(mode == VrHalfDuplex && vr_running, steps);
            }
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
            if self.profile.assistant == VrHalfDuplex && self.profile.close_mic_before_direct_reply
            {
                steps.push_back(MicEnd);
            }
        }
        steps.push_back(VrInit {
            rate: 16_000,
            channels: 1,
        });
        self.playback = Playback::Vr;
    }

    fn finish_reply(&mut self, release: bool, steps: &mut VecDeque<AudioStep>) {
        if !release {
            self.stop_vr(steps);
            return;
        }
        if self.profile.idle_before_vr_stop {
            steps.push_back(ReportVrModule(Idle));
            self.stop_vr(steps);
        } else {
            self.stop_vr(steps);
            steps.push_back(ReportVrModule(Idle));
        }
        steps.push_back(VoiceReleased);
    }

    pub(super) fn stop_vr(&mut self, steps: &mut VecDeque<AudioStep>) {
        if self.playback == Playback::Vr {
            steps.push_back(VrStop);
        }
        self.playback = Playback::Idle;
    }

    pub fn end(mut self, vr_running: bool, playing: bool, steps: &mut VecDeque<AudioStep>) {
        if self.profile.assistant == VrHalfDuplex && self.playback == Playback::Vr {
            self.finish_reply(vr_running, steps);
        } else {
            if playing {
                steps.push_back(TtsEnd);
            } else if self.playback == Playback::Vr {
                steps.push_back(VrStop);
            }
            if self.listening {
                steps.push_back(MicEnd);
            }
            if vr_running {
                steps.extend([ReportVrModule(Idle), VoiceReleased]);
            }
        }
        // After Finish the host may already have handed off the next prompt.
        if !self.finishing {
            steps.push_back(DiscardNavi);
        }
        steps.push_back(AssistantChanged(None));
    }
}

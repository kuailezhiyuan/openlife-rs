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
enum TtsReply {
    Idle,
    // A TTS segment survives the player's idle timeout.
    Active(u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VrHalfReply {
    Idle,
    AwaitingPcm,
    Playing,
}

pub(super) struct TtsTurn {
    listening: bool,
    reply: TtsReply,
}

pub(super) struct VrHalfTurn {
    listening: bool,
    reply: VrHalfReply,
    // The previous player can drain while the next segment awaits its first PCM.
    vr_stop_at: Option<Instant>,
}

pub(super) struct VrFullTurn {
    listening: bool,
    replying: bool,
}

enum TurnKind {
    Tts(TtsTurn),
    VrHalf(VrHalfTurn),
    VrFull(VrFullTurn),
}

pub(super) struct Turn {
    pub(super) finishing: bool,
    kind: TurnKind,
}

impl Turn {
    pub fn new(mode: AssistantMode) -> Self {
        let kind = match mode {
            TtsHalfDuplex => TurnKind::Tts(TtsTurn {
                listening: false,
                reply: TtsReply::Idle,
            }),
            VrHalfDuplex => TurnKind::VrHalf(VrHalfTurn {
                listening: false,
                reply: VrHalfReply::Idle,
                vr_stop_at: None,
            }),
            VrFullDuplex => TurnKind::VrFull(VrFullTurn {
                listening: false,
                replying: false,
            }),
        };
        Self {
            finishing: false,
            kind,
        }
    }

    pub fn tts_rate(&self) -> Option<u32> {
        match &self.kind {
            TurnKind::Tts(t) => match t.reply {
                TtsReply::Active(rate) => Some(rate),
                TtsReply::Idle => None,
            },
            _ => None,
        }
    }

    pub fn vr_stop_at(&self) -> Option<Instant> {
        match &self.kind {
            TurnKind::VrHalf(t) => t.vr_stop_at,
            _ => None,
        }
    }

    pub fn arm_vr_hold(&mut self, until: Instant) {
        let TurnKind::VrHalf(turn) = &mut self.kind else {
            unreachable!("only half-duplex VR replies hold Ch5");
        };
        turn.vr_stop_at = Some(until);
    }

    pub fn take_expired_vr_stop(&mut self, now: Instant) -> bool {
        match &mut self.kind {
            TurnKind::VrHalf(turn) if turn.vr_stop_at.is_some_and(|at| at <= now) => {
                turn.vr_stop_at = None;
                true
            }
            _ => false,
        }
    }

    pub fn state(&self, playing: bool) -> AssistantState {
        match &self.kind {
            TurnKind::Tts(t) => AssistantState {
                mode: TtsHalfDuplex,
                microphone_active: t.listening,
                reply_active: playing,
            },
            TurnKind::VrHalf(t) => AssistantState {
                mode: VrHalfDuplex,
                microphone_active: t.listening,
                reply_active: playing || t.reply == VrHalfReply::Playing,
            },
            TurnKind::VrFull(t) => AssistantState {
                mode: VrFullDuplex,
                microphone_active: t.listening,
                reply_active: playing || t.replying,
            },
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
        let (mut playing, tail_rate) = match prompt {
            Prompt::Playing { tail_rate, .. } => (true, *tail_rate),
            _ => (false, None),
        };
        let before = turn.state(playing);
        let ending = matches!(command, ReplyEnded | Finish);
        if matches!(command, End) {
            return self.release(vr_running, playing);
        }
        // Only a turn still draining after Finish can be resumed by Start.
        if matches!(command, Start { .. }) && !turn.finishing {
            return;
        }
        if matches!(command, Start { microphone: false }) {
            steps.push_back(AssistantChanged(Some(before)));
            turn.finishing = false;
            return;
        }
        if ending {
            turn.finishing |= command == Finish;
            let keep_draining = match &mut turn.kind {
                TurnKind::Tts(t) => {
                    if let TtsReply::Active(rate) = t.reply {
                        if playing {
                            steps.push_back(ArmTts(TTS_HOLD, Some(rate)));
                        }
                    }
                    t.reply = TtsReply::Idle;
                    playing
                }
                TurnKind::VrHalf(t) => {
                    if t.reply == VrHalfReply::Playing {
                        steps.extend([ReportVrModule(Idle), HoldVr]);
                        t.reply = VrHalfReply::Idle;
                        true
                    } else {
                        t.reply = VrHalfReply::Idle;
                        playing || t.vr_stop_at.is_some()
                    }
                }
                TurnKind::VrFull(t) => {
                    if t.replying {
                        steps.push_back(VrStop);
                        t.replying = false;
                    }
                    playing
                }
            };
            if turn.finishing && !keep_draining {
                return self.release(vr_running, false);
            }
        } else {
            let handled = match &mut turn.kind {
                TurnKind::Tts(t) => t.handle(command, &mut playing, tail_rate, steps),
                TurnKind::VrHalf(t) => t.handle(command, vr_running, &mut playing, steps),
                TurnKind::VrFull(t) => t.handle(command, vr_running, steps),
            };
            if !handled {
                return;
            }
            turn.finishing = false;
        }
        let after = turn.state(playing);
        if before != after {
            steps.push_back(AssistantChanged(Some(after)));
        }
    }
}

fn valid_pcm(channel: u32, data: &[u8]) -> bool {
    let bytes = data.len();
    if bytes == 0 || bytes > frame::max_body(channel) as usize || !bytes.is_multiple_of(2) {
        tracing::warn!(bytes, channel, "invalid assistant PCM");
        return false;
    }
    true
}

impl TtsTurn {
    fn handle(
        &mut self,
        command: AssistantCommand,
        playing: &mut bool,
        tail_rate: Option<u32>,
        steps: &mut VecDeque<AudioStep>,
    ) -> bool {
        match command {
            Start { microphone: true } | Microphone(true) if !self.listening => {
                if *playing {
                    steps.push_back(TtsEnd);
                    *playing = false;
                }
                self.reply = TtsReply::Idle;
                steps.extend([MicStart, ReportVrModule(Running)]);
                self.listening = true;
            }
            Microphone(false) if self.listening => self.stop_listening(steps),
            ReplyAt { rate } if rate == 0 || rate > i32::MAX as u32 => {
                tracing::warn!(rate, mode = ?TtsHalfDuplex, "invalid assistant reply format");
                return false;
            }
            Reply | ReplyAt { .. } if !*playing || tail_rate.is_some() => {
                self.stop_listening(steps);
                let rate = match command {
                    ReplyAt { rate } => rate,
                    _ => 16_000,
                };
                self.reply = TtsReply::Active(rate);
                if let Some(previous) = tail_rate {
                    if previous == rate {
                        steps.push_back(ArmTts(TTS_HOLD, None));
                    } else {
                        steps.push_back(TtsEnd);
                        *playing = false;
                    }
                }
            }
            Data { timestamp_ms, data } if self.reply != TtsReply::Idle || tail_rate.is_some() => {
                if !valid_pcm(frame::TTS, &data) {
                    return false;
                }
                if let Some(rate) = tail_rate {
                    self.reply = TtsReply::Active(rate);
                }
                if !*playing {
                    steps.push_back(TtsInit);
                }
                steps.push_back(TtsData { timestamp_ms, data });
                *playing = true;
            }
            _ => return false,
        }
        true
    }

    fn stop_listening(&mut self, steps: &mut VecDeque<AudioStep>) {
        if self.listening {
            self.listening = false;
            steps.extend([MicEnd, ReportVrModule(Idle), VoiceReleased]);
        }
    }
}

impl VrHalfTurn {
    fn handle(
        &mut self,
        command: AssistantCommand,
        vr_running: bool,
        playing: &mut bool,
        steps: &mut VecDeque<AudioStep>,
    ) -> bool {
        match command {
            Start { microphone: true } | Microphone(true) if !self.listening => {
                self.stop_reply(*playing, steps);
                *playing = false;
                steps.extend([MicStart, ReportVrModule(Running)]);
                self.listening = true;
            }
            Microphone(false) if self.listening => {
                self.listening = false;
                steps.extend([MicEnd, ReportVrModule(Idle), VoiceReleased]);
            }
            ReplyAt { rate } => {
                tracing::warn!(rate, mode = ?VrHalfDuplex, "invalid assistant reply format");
                return false;
            }
            Reply if self.reply == VrHalfReply::Idle => {
                if self.listening {
                    self.listening = false;
                    steps.extend([MicEnd, ReportVrModule(Idle), VoiceReleased]);
                }
                self.reply = VrHalfReply::AwaitingPcm;
            }
            Data { timestamp_ms, data } if self.reply != VrHalfReply::Idle => {
                if !valid_pcm(frame::VR, &data) {
                    return false;
                }
                if self.reply == VrHalfReply::AwaitingPcm {
                    if !vr_running {
                        steps.push_back(ReportVrModule(Running));
                    }
                    if self.vr_stop_at.take().is_some() {
                        steps.push_back(VrStop);
                    }
                    steps.push_back(VrInit);
                    self.reply = VrHalfReply::Playing;
                }
                steps.push_back(VrData { timestamp_ms, data });
            }
            _ => return false,
        }
        true
    }

    fn stop_reply(&mut self, playing: bool, steps: &mut VecDeque<AudioStep>) {
        if playing {
            steps.push_back(TtsEnd);
        } else if self.vr_stop_at.take().is_some() {
            steps.extend([VrStop, VoiceReleased]);
        } else if self.reply == VrHalfReply::Playing {
            steps.extend([ReportVrModule(Idle), VrStop, VoiceReleased]);
        }
        self.reply = VrHalfReply::Idle;
    }
}

impl VrFullTurn {
    fn handle(
        &mut self,
        command: AssistantCommand,
        vr_running: bool,
        steps: &mut VecDeque<AudioStep>,
    ) -> bool {
        match command {
            Start { microphone: true } | Microphone(true) if !self.listening => {
                if !vr_running {
                    steps.push_back(ReportVrModule(Running));
                }
                steps.push_back(MicStart);
                self.listening = true;
            }
            Microphone(false) if self.listening => {
                self.listening = false;
                steps.push_back(MicEnd);
            }
            ReplyAt { rate } => {
                tracing::warn!(rate, mode = ?VrFullDuplex, "invalid assistant reply format");
                return false;
            }
            Reply if !self.replying => {
                if !vr_running {
                    steps.push_back(ReportVrModule(Running));
                }
                steps.push_back(VrInit);
                self.replying = true;
            }
            Data { timestamp_ms, data } if self.replying => {
                if !valid_pcm(frame::VR, &data) {
                    return false;
                }
                steps.push_back(VrData { timestamp_ms, data });
            }
            _ => return false,
        }
        true
    }
}

impl Turn {
    pub(super) fn interrupt_vr(&mut self, steps: &mut VecDeque<AudioStep>) {
        match &mut self.kind {
            TurnKind::VrHalf(t) if t.reply == VrHalfReply::Playing => {
                steps.push_back(VrStop);
                t.reply = VrHalfReply::Idle;
            }
            TurnKind::VrFull(t) if t.replying => {
                steps.push_back(VrStop);
                t.replying = false;
            }
            _ => {}
        }
    }

    pub fn end(self, vr_running: bool, playing: bool, steps: &mut VecDeque<AudioStep>) {
        let (releasing_reply, listening) = match self.kind {
            TurnKind::Tts(t) => {
                if playing {
                    steps.push_back(TtsEnd);
                }
                (false, t.listening)
            }
            TurnKind::VrHalf(mut t) => {
                let releasing = t.reply == VrHalfReply::Playing;
                t.stop_reply(playing, steps);
                (releasing, t.listening)
            }
            TurnKind::VrFull(t) => {
                if playing {
                    steps.push_back(TtsEnd);
                } else if t.replying {
                    steps.push_back(VrStop);
                }
                (false, t.listening)
            }
        };
        if listening {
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

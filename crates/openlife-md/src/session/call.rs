//! Call routing and ordered writes. The session owns the FIFO and write completions.
use super::audio::{AudioCommand, VrStatus};
use crate::frame;

/// Playback route and microphone capability for one call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallMode {
    /// TTS downlink without requesting the car microphone.
    #[default]
    DownlinkOnly,
    /// Media downlink with independent microphone capture.
    MediaMic,
    /// TTS downlink with independent microphone capture.
    TtsMic,
    /// Playback and capture share the VR channel.
    VrDuplex,
    /// No call audio in either direction.
    Muted,
}

impl CallMode {
    /// PCM16LE playback format as (sample rate in Hz, channel count).
    pub fn playback_format(self) -> Option<(u32, u16)> {
        match self {
            Self::MediaMic => Some((48_000, 2)),
            Self::DownlinkOnly | Self::TtsMic | Self::VrDuplex => Some((16_000, 1)),
            Self::Muted => None,
        }
    }

    fn allows_microphone(self) -> bool {
        matches!(self, Self::MediaMic | Self::TtsMic | Self::VrDuplex)
    }
}

/// Host requests for the current call.
#[derive(Debug, PartialEq, Eq)]
pub enum CallCommand {
    /// Start a call using the profile's [CallMode]. Set microphone only when
    /// the host recorder has actually requested capture.
    Start {
        microphone: bool,
    },
    /// Change recorder demand while keeping the same player and module state.
    Microphone(bool),
    /// One or more complete PCM16LE frames in [CallMode::playback_format].
    Pcm {
        timestamp_ms: u32,
        data: Vec<u8>,
    },
    End,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    Audio(AudioCommand),
    MediaInit,
    MediaStop,
    MediaData { timestamp_ms: u32, data: Vec<u8> },
    TtsInit,
    TtsEnd,
    TtsData { timestamp_ms: u32, data: Vec<u8> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Call {
    pub(super) mode: CallMode,
    // Requested capture. The session tracks actual recording after write completion.
    microphone: bool,
}

use AudioCommand::{MicEnd, MicStart, ReportVrModule, SetVrModule, VrData, VrInit, VrStop};
use CallMode::*;
use Step::*;
use VrStatus::{Idle, Running};

impl Call {
    pub(super) fn new(mode: CallMode, microphone: bool) -> (Self, Vec<Step>) {
        let microphone = microphone && mode.allows_microphone();
        let call = Self { mode, microphone };
        let mic = microphone.then_some(Audio(MicStart));
        let mut steps = Vec::new();
        match mode {
            DownlinkOnly => steps.push(TtsInit),
            // Carlife_on_box d9397d90 NativeCallSessionTest: the new media
            // player must open between the Ch1 report and recorder request.
            MediaMic => {
                steps.push(Audio(ReportVrModule(Running)));
                steps.push(MediaInit);
                steps.extend(mic);
            }
            // CatPlay P2L 5b79a9d microphone_recording orders Ch1 reports
            // around capture. Here they span the full TTS call, even on pause.
            TtsMic => {
                steps.push(Audio(ReportVrModule(Running)));
                steps.extend(mic);
                steps.push(TtsInit);
            }
            // cp2cl f73ed16: SetVrModule writes VR_MODULE_STATUS then MODULE_STATUS.
            VrDuplex => {
                steps.extend(mic);
                steps.push(Audio(SetVrModule(Running)));
                steps.push(Audio(VrInit {
                    rate: 16_000,
                    channels: 1,
                }));
            }
            Muted => {}
        }
        (call, steps)
    }

    pub(super) fn microphone(&mut self, active: bool) -> Vec<Step> {
        if active == self.microphone || !self.mode.allows_microphone() {
            return Vec::new();
        }
        self.microphone = active;
        vec![Audio(if active { MicStart } else { MicEnd })]
    }

    pub(super) fn end(self) -> Vec<Step> {
        let mic = self.microphone.then_some(Audio(MicEnd));
        let mut steps = Vec::new();
        match self.mode {
            DownlinkOnly => steps.push(TtsEnd),
            MediaMic => {
                steps.extend(mic);
                steps.push(MediaStop);
                steps.push(Audio(ReportVrModule(Idle)));
            }
            TtsMic => {
                steps.push(TtsEnd);
                steps.extend(mic);
                steps.push(Audio(ReportVrModule(Idle)));
            }
            VrDuplex => {
                steps.push(Audio(VrStop));
                steps.extend(mic);
                steps.push(Audio(SetVrModule(Idle)));
            }
            Muted => {}
        }
        steps
    }

    pub(super) fn pcm(&self, timestamp_ms: u32, data: Vec<u8>) -> Option<Step> {
        let mode = self.mode;
        let bytes = data.len();
        let (channel, step) = match mode {
            MediaMic => (frame::MEDIA, MediaData { timestamp_ms, data }),
            DownlinkOnly | TtsMic => (frame::TTS, TtsData { timestamp_ms, data }),
            VrDuplex => (frame::VR, Audio(VrData { timestamp_ms, data })),
            Muted => return None,
        };
        let (_, channels) = mode.playback_format()?;
        let frame_bytes = usize::from(channels) * size_of::<i16>();
        let limit = frame::max_body(channel) as usize;
        if bytes == 0 || bytes > limit || !bytes.is_multiple_of(frame_bytes) {
            tracing::warn!(
                ?mode,
                channel,
                timestamp_ms,
                bytes,
                limit,
                frame_bytes,
                "invalid call PCM"
            );
            return None;
        }
        Some(step)
    }
}

#[cfg(test)]
mod tests;

//! Call mode, playback format and the ordered steps for each transport.
use super::audio::AudioStep as Step;
use super::voice::VrStatus;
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
    /// Muted calls leave the current audio owner alone (e.g. Bluetooth calls).
    Start {
        microphone: bool,
        muted: bool,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Call {
    pub(super) mode: CallMode,
    // Requested capture. The session tracks actual recording after write completion.
    microphone: bool,
}

use CallMode::*;
use Step::*;
use VrStatus::{Idle, Running};

impl Call {
    pub(super) fn new(mode: CallMode, microphone: bool) -> (Self, Vec<Step>) {
        let microphone = microphone && mode.allows_microphone();
        let call = Self { mode, microphone };
        let mic = microphone.then_some(MicStart);
        let mut steps = Vec::new();
        match mode {
            DownlinkOnly => steps.push(TtsInit),
            // Carlife_on_box d9397d90 NativeCallSessionTest: the new media
            // player must open between the Ch1 report and recorder request.
            MediaMic => {
                steps.push(ReportVrModule(Running));
                steps.push(MediaInit);
                steps.extend(mic);
            }
            // CatPlay P2L 5b79a9d microphone_recording orders Ch1 reports
            // around capture. Here they span the full TTS call, even on pause.
            TtsMic => {
                steps.push(ReportVrModule(Running));
                steps.extend(mic);
                steps.push(TtsInit);
            }
            // cp2cl f73ed16: write VR_MODULE_STATUS then MODULE_STATUS.
            VrDuplex => {
                steps.extend(mic);
                steps.push(VrModuleStatus(Running));
                steps.push(ReportVrModule(Running));
                steps.push(VrInit);
            }
            Muted => {}
        }
        (call, steps)
    }

    pub(super) fn microphone(&mut self, active: bool) -> Option<Step> {
        if active == self.microphone || !self.mode.allows_microphone() {
            return None;
        }
        self.microphone = active;
        Some(if active { MicStart } else { MicEnd })
    }

    pub(super) fn end(self) -> Vec<Step> {
        let mic = self.microphone.then_some(MicEnd);
        let mut steps = Vec::new();
        match self.mode {
            DownlinkOnly => steps.push(TtsEnd),
            MediaMic => {
                steps.extend(mic);
                steps.push(MediaStop);
                steps.push(ReportVrModule(Idle));
            }
            TtsMic => {
                steps.push(TtsEnd);
                steps.extend(mic);
                steps.push(ReportVrModule(Idle));
            }
            VrDuplex => {
                steps.push(VrStop);
                steps.extend(mic);
                steps.push(VrModuleStatus(Idle));
                steps.push(ReportVrModule(Idle));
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
            VrDuplex => (frame::VR, VrData { timestamp_ms, data }),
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
mod tests {
    use super::*;

    fn start(mode: CallMode, microphone: bool) -> (Call, Vec<Step>) {
        Call::new(mode, microphone)
    }

    #[test]
    fn playback_formats_match_the_wire_players() {
        assert_eq!(CallMode::default(), DownlinkOnly);
        assert_eq!(MediaMic.playback_format(), Some((48_000, 2)));
        for mode in [DownlinkOnly, TtsMic, VrDuplex] {
            assert_eq!(mode.playback_format(), Some((16_000, 1)));
        }
        assert_eq!(Muted.playback_format(), None);
    }

    #[test]
    fn media_player_opens_between_module_report_and_mic_start() {
        let (call, steps) = start(MediaMic, true);
        assert_eq!(steps, [ReportVrModule(Running), MediaInit, MicStart]);
        assert_eq!(
            call.pcm(21, vec![1, 2, 3, 4]),
            Some(MediaData {
                timestamp_ms: 21,
                data: vec![1, 2, 3, 4]
            })
        );
        assert_eq!(call.end(), [MicEnd, MediaStop, ReportVrModule(Idle)]);
    }

    #[test]
    fn tts_player_stays_inside_the_recording_session() {
        let (call, steps) = start(TtsMic, true);
        assert_eq!(steps, [ReportVrModule(Running), MicStart, TtsInit]);
        assert_eq!(
            call.pcm(17, vec![3, 4]),
            Some(TtsData {
                timestamp_ms: 17,
                data: vec![3, 4]
            })
        );
        assert_eq!(call.end(), [TtsEnd, MicEnd, ReportVrModule(Idle)]);
    }

    #[test]
    fn vr_duplex_requests_recording_before_both_status_writes_and_playback() {
        let (call, steps) = start(VrDuplex, true);
        assert_eq!(
            steps,
            [
                MicStart,
                VrModuleStatus(Running),
                ReportVrModule(Running),
                VrInit
            ]
        );
        assert_eq!(
            call.pcm(7_000, vec![0xaa, 0xbb]),
            Some(VrData {
                timestamp_ms: 7_000,
                data: vec![0xaa, 0xbb],
            })
        );
        assert_eq!(
            call.end(),
            [VrStop, MicEnd, VrModuleStatus(Idle), ReportVrModule(Idle)]
        );
    }

    #[test]
    fn recorder_changes_only_emit_mic_commands_and_end_closes_only_a_live_recorder() {
        for mode in [MediaMic, TtsMic, VrDuplex] {
            let (live, mut opening) = start(mode, true);
            let mut closing = live.end();
            let (mut delayed, steps) = start(mode, false);
            opening.retain(|step| *step != MicStart);
            assert_eq!(steps, opening);
            assert!(delayed.microphone(false).is_none());
            assert_eq!(delayed.microphone(true), Some(MicStart));
            assert!(delayed.microphone(true).is_none());
            assert_eq!(delayed.microphone(false), Some(MicEnd));
            assert_eq!(delayed.microphone(true), Some(MicStart));
            assert_eq!(delayed.end(), closing);

            closing.retain(|step| *step != MicEnd);
            assert_eq!(start(mode, false).0.end(), closing);
            let (mut stopped, _) = start(mode, true);
            assert_eq!(stopped.microphone(false), Some(MicEnd));
            assert!(stopped.microphone(false).is_none());
            assert_eq!(stopped.end(), closing);
        }
    }

    #[test]
    fn downlink_only_plays_tts_and_never_opens_a_microphone() {
        let (mut call, steps) = start(DownlinkOnly, true);
        assert_eq!(steps, [TtsInit]);
        assert!(call.microphone(false).is_none());
        assert!(call.microphone(true).is_none());
        assert_eq!(
            call.pcm(42, vec![1, 2]),
            Some(TtsData {
                timestamp_ms: 42,
                data: vec![1, 2]
            })
        );
        assert_eq!(call.end(), [TtsEnd]);
    }

    #[test]
    fn muted_call_emits_nothing() {
        let (mut call, steps) = start(Muted, true);
        assert!(steps.is_empty());
        assert!(call.microphone(false).is_none());
        assert!(call.microphone(true).is_none());
        assert_eq!(call.pcm(42, vec![1, 2]), None);
        assert!(call.end().is_empty());
    }

    #[test]
    fn only_complete_nonempty_pcm_frames_within_the_channel_limit_are_sent() {
        for (mode, channel, frame_bytes) in [
            (MediaMic, frame::MEDIA, 4),
            (TtsMic, frame::TTS, 2),
            (DownlinkOnly, frame::TTS, 2),
            (VrDuplex, frame::VR, 2),
        ] {
            let (call, _) = start(mode, false);
            let limit = frame::max_body(channel) as usize;
            for bytes in [0, frame_bytes / 2, limit - 1, limit + frame_bytes] {
                assert_eq!(call.pcm(0, vec![0; bytes]), None, "{mode:?} {bytes}");
            }
            for bytes in [frame_bytes, limit] {
                assert!(call.pcm(0, vec![0; bytes]).is_some(), "{mode:?} {bytes}");
            }
        }
    }
}

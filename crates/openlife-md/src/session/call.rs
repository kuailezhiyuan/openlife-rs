//! Call routing and ordered writes. The session owns the FIFO and write completions.
use super::behavior::SessionEvent;
use super::voice::{AfterWrite, AudioCommand, VrStatus};
use super::{proto, Prompt, Session};
use crate::frame;
use crate::service::{MEDIA_DATA, MEDIA_INIT, MEDIA_STOP, NAVI_TTS_DATA};
use anyhow::Result;
use openlife_proto::transport::Sender;
use std::collections::VecDeque;
use tokio::sync::mpsc;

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
    /// Override the profile's [CallMode] for this call only.
    StartWithMode {
        mode: CallMode,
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

impl CallCommand {
    /// Use the profile's mode when `mode` is `None`. Request the microphone
    /// only when the host recorder has requested capture.
    pub fn start(mode: Option<CallMode>, microphone: bool) -> Self {
        match mode {
            Some(mode) => Self::StartWithMode { mode, microphone },
            None => Self::Start { microphone },
        }
    }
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
pub(super) fn discard<T>(rx: &mut Option<mpsc::Receiver<T>>) {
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

    pub(super) async fn call_command(&mut self, command: CallCommand) -> Result<()> {
        match command {
            CallCommand::Start { microphone } | CallCommand::StartWithMode { microphone, .. } => {
                if self.calls.active.is_some() {
                    tracing::debug!("carlife.call_start_ignored reason=already_active");
                    return Ok(());
                }
                let mode = if let CallCommand::StartWithMode { mode, .. } = command {
                    mode
                } else {
                    self.behavior.call_mode()
                };
                let (call, steps) = Call::new(mode, microphone);
                self.calls.active = Some(call);
                self.notify_call_changed(Some(mode));
                if mode == CallMode::Muted {
                    return Ok(());
                }
                // Retire the previous owner through its own termination path.
                // In particular a Siri reply owes VR_STOP before VR_IDLE.
                self.release_speech().await?;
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
                self.calls.releasing = false;
                self.notify_call_changed(None);
            }
        }
        Ok(())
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
        assert_eq!(
            steps,
            [Audio(ReportVrModule(Running)), MediaInit, Audio(MicStart)]
        );
        assert_eq!(
            call.pcm(21, vec![1, 2, 3, 4]),
            Some(MediaData {
                timestamp_ms: 21,
                data: vec![1, 2, 3, 4]
            })
        );
        assert_eq!(
            call.end(),
            [Audio(MicEnd), MediaStop, Audio(ReportVrModule(Idle))]
        );
    }

    #[test]
    fn tts_player_stays_inside_the_recording_session() {
        let (call, steps) = start(TtsMic, true);
        assert_eq!(
            steps,
            [Audio(ReportVrModule(Running)), Audio(MicStart), TtsInit]
        );
        assert_eq!(
            call.pcm(17, vec![3, 4]),
            Some(TtsData {
                timestamp_ms: 17,
                data: vec![3, 4]
            })
        );
        assert_eq!(
            call.end(),
            [TtsEnd, Audio(MicEnd), Audio(ReportVrModule(Idle))]
        );
    }

    #[test]
    fn vr_duplex_requests_recording_before_both_status_writes_and_playback() {
        let (call, steps) = start(VrDuplex, true);
        assert_eq!(
            steps,
            [
                Audio(MicStart),
                Audio(SetVrModule(Running)),
                Audio(VrInit {
                    rate: 16_000,
                    channels: 1
                }),
            ]
        );
        assert_eq!(
            call.pcm(7_000, vec![0xaa, 0xbb]),
            Some(Audio(VrData {
                timestamp_ms: 7_000,
                data: vec![0xaa, 0xbb],
            }))
        );
        assert_eq!(
            call.end(),
            [Audio(VrStop), Audio(MicEnd), Audio(SetVrModule(Idle))]
        );
    }

    #[test]
    fn recorder_changes_only_emit_mic_commands_and_end_closes_only_a_live_recorder() {
        for mode in [MediaMic, TtsMic, VrDuplex] {
            let (live, mut opening) = start(mode, true);
            let mut closing = live.end();
            let (mut delayed, steps) = start(mode, false);
            opening.retain(|step| *step != Audio(MicStart));
            assert_eq!(steps, opening);
            assert!(delayed.microphone(false).is_empty());
            assert_eq!(delayed.microphone(true), [Audio(MicStart)]);
            assert!(delayed.microphone(true).is_empty());
            assert_eq!(delayed.microphone(false), [Audio(MicEnd)]);
            assert_eq!(delayed.microphone(true), [Audio(MicStart)]);
            assert_eq!(delayed.end(), closing);

            closing.retain(|step| *step != Audio(MicEnd));
            assert_eq!(start(mode, false).0.end(), closing);
            let (mut stopped, _) = start(mode, true);
            assert_eq!(stopped.microphone(false), [Audio(MicEnd)]);
            assert!(stopped.microphone(false).is_empty());
            assert_eq!(stopped.end(), closing);
        }
    }

    #[test]
    fn downlink_only_plays_tts_and_never_opens_a_microphone() {
        let (mut call, steps) = start(DownlinkOnly, true);
        assert_eq!(steps, [TtsInit]);
        assert!(call.microphone(false).is_empty());
        assert!(call.microphone(true).is_empty());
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
        assert!(call.microphone(false).is_empty());
        assert!(call.microphone(true).is_empty());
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

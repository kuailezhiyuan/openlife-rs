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

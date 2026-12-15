use super::*;
use openlife_proto::proto::media_init;

#[test]
fn touch_formats_and_pointer_indices() {
    for (mode, action, points, id) in [
        ("action3", 0x105, 2, TOUCH_MULTI),
        ("action", 2, 2, TOUCH_ACTION),
        ("legacy", 6, 2, TOUCH_POINTER_UP),
        ("legacy", 0x106, 2, TOUCH_OTHER_POINTER_UP),
        ("gesture", 7, 1, TOUCH_LONG_PRESS),
    ] {
        let input = json!({"mode":mode,"action":action,"points":&[[0,0,0],[1,1279,719]][..points]});
        let event = touch(&input.to_string(), (1280, 720)).unwrap();
        assert_eq!(event.service_type(), id);
        assert_eq!(InputEvent::decode(id, &event.encode()), Some(event));
    }
}

#[test]
fn rejects_invalid_contacts() {
    for points in [
        json!([]),
        json!([[0, 1280, 0]]),
        json!([[0, 1, 1], [0, 2, 2]]),
    ] {
        let input = json!({"mode":"action3","action":2,"points":points});
        assert!(touch(&input.to_string(), (1280, 720)).is_err());
    }
}

#[test]
fn independent_audio_lanes_and_stop() {
    let mut formats = [(0, 0); 3];
    let mut send = |service_type, body| {
        pcm(
            &mut formats,
            openlife_proto::Message {
                service_type,
                body,
                timestamp_ms: Some(0),
            },
        )
    };
    send(MEDIA_INIT, media_init(44100, 2)).unwrap();
    send(NAVI_TTS_INIT, media_init(16000, 1)).unwrap();
    assert_eq!(
        send(MEDIA_DATA, vec![1, 2, 3, 4]).unwrap().unwrap(),
        [3, 0, 0, 172, 68, 2, 1, 2, 3, 4]
    );
    assert_eq!(
        send(NAVI_TTS_DATA, vec![1, 2]).unwrap().unwrap(),
        [4, 0, 0, 62, 128, 1, 1, 2]
    );
    assert!(send(NAVI_TTS_END, vec![]).unwrap().is_none());
    assert!(send(NAVI_TTS_DATA, vec![1, 2]).is_err());
    assert_eq!(
        send(MEDIA_STOP, vec![]).unwrap().unwrap(),
        [3, 0, 0, 0, 0, 0]
    );
    assert!(send(MEDIA_DATA, vec![1, 2]).unwrap().is_none());
}

#[test]
fn parses_usb_aoa_retry_and_discover_args() {
    assert_eq!(
        parse_args(["--usb", "--aoa", "--retry"].into_iter().map(String::from)).unwrap(),
        Target::Usb {
            serial: None,
            allow_aoa_switch: true,
            retry: true,
            strict_auth: true,
            trace: false,
        }
    );
    assert_eq!(
        parse_args(
            ["--usb", "--aoa", "--lenient-auth", "--trace"]
                .into_iter()
                .map(String::from)
        )
        .unwrap(),
        Target::Usb {
            serial: None,
            allow_aoa_switch: true,
            retry: false,
            strict_auth: false,
            trace: true,
        }
    );
    assert_eq!(
        parse_args(["--usb", "ABC123"].into_iter().map(String::from)).unwrap(),
        Target::Usb {
            serial: Some("ABC123".into()),
            allow_aoa_switch: true,
            retry: false,
            strict_auth: true,
            trace: false,
        }
    );
    assert_eq!(
        parse_args(["--discover"].into_iter().map(String::from)).unwrap(),
        Target::Discover {
            strict_auth: true,
            trace: false,
        }
    );
    assert!(parse_args(["--host"].into_iter().map(String::from)).is_err());
}

#[test]
fn parses_key_and_pause_resume_ws_commands() {
    assert!(matches!(
        parse_ws_command(r#"{"kind":"key","code":14}"#, None).unwrap(),
        Command::Input(InputEvent::Key(14))
    ));
    assert!(matches!(
        parse_ws_command(r#"{"kind":"control","action":"pause"}"#, Some((1280, 720))).unwrap(),
        Command::Pause
    ));
    assert!(matches!(
        parse_ws_command(r#"{"kind":"control","action":"resume"}"#, Some((1280, 720))).unwrap(),
        Command::Resume
    ));
    assert!(parse_ws_command(r#"{"kind":"control","action":"bad"}"#, None).is_err());
}

#[test]
fn formats_audio_summary() {
    assert_eq!(audio_summary(&[(0, 0); 3]), "音频空闲");
    assert_eq!(
        audio_summary(&[(44100, 2), (16000, 1), (0, 0)]),
        "MEDIA 44.1kHz/2ch · TTS 16kHz/1ch"
    );
}

#[test]
fn parses_protocol_dialect_profiles() {
    assert_eq!(parse_profile("auto"), Some(RequestedProfile::Auto));
    assert_eq!(
        parse_profile("2.0"),
        Some(RequestedProfile::Fixed((
            (2, 0),
            HandshakeDialect::Standard,
            PLAIN_FEATURES
        )))
    );
    assert_eq!(
        parse_profile("3.0-plain"),
        Some(RequestedProfile::Fixed((
            (3, 0),
            HandshakeDialect::SystemPlain30,
            PLAIN_FEATURES
        )))
    );
    assert_eq!(
        parse_profile("3.2"),
        Some(RequestedProfile::Fixed((
            (3, 2),
            HandshakeDialect::SystemPlain32,
            PLAIN_FEATURES
        )))
    );
    let Some(RequestedProfile::Fixed((ver, dialect, features))) = parse_profile("4.1") else {
        panic!("expected fixed 4.1 profile");
    };
    assert_eq!(ver, (4, 1));
    assert_eq!(dialect, HandshakeDialect::CarWithEncrypted41);
    assert!(features.contains(&("CONTENT_ENCRYPTION", 1)));
    assert!(parse_profile("9.9").is_none());

    let usb_features = build_features(features, true);
    assert!(usb_features.contains(&("I_FRAME_INTERVAL", 300)));
    assert!(usb_features.contains(&("USB_MTU", 16384)));
    assert!(usb_features.contains(&("CONNECT_TYPE", 2)));

    let tcp_features = build_features(features, false);
    assert!(tcp_features.contains(&("I_FRAME_INTERVAL", 300)));
    assert!(!tcp_features.iter().any(|(k, _)| *k == "USB_MTU"));
    assert!(tcp_features.contains(&("CONNECT_TYPE", 5)));
}

#[test]
fn auto_probe_stops_on_transport_video_sync_or_exhausted_dialects() {
    use openlife_hu::probe::{DialectSelection, ProbeEvidence, RoundEnd};

    let mut selection = DialectSelection::new(true, HandshakeDialect::CarWithEncrypted41);
    let mut tried = vec![selection.current()];
    let mut rounds = 1;

    assert!(next_auto_probe_delay(
        &mut selection,
        &mut tried,
        &mut rounds,
        ProbeEvidence::default(),
        RoundEnd::Transport,
    )
    .is_none());

    assert!(next_auto_probe_delay(
        &mut selection,
        &mut tried,
        &mut rounds,
        ProbeEvidence {
            video_sync: true,
            ..Default::default()
        },
        RoundEnd::VideoStartup,
    )
    .is_none());

    let reject = ProbeEvidence {
        version_rejected: true,
        ..Default::default()
    };
    assert!(next_auto_probe_delay(
        &mut selection,
        &mut tried,
        &mut rounds,
        reject,
        RoundEnd::Command
    )
    .is_some());
    assert_eq!(selection.current(), HandshakeDialect::SystemPlain30);

    // Same-dialect retries (switched: false) are allowed within MAX_AUTO_PROBE_ROUNDS.
    assert!(next_auto_probe_delay(
        &mut selection,
        &mut tried,
        &mut rounds,
        ProbeEvidence::default(),
        RoundEnd::Command
    )
    .is_some());
    assert_eq!(selection.current(), HandshakeDialect::SystemPlain30);

    assert!(next_auto_probe_delay(
        &mut selection,
        &mut tried,
        &mut rounds,
        reject,
        RoundEnd::Command
    )
    .is_some());
    assert_eq!(selection.current(), HandshakeDialect::SystemPlain32);
    assert!(next_auto_probe_delay(
        &mut selection,
        &mut tried,
        &mut rounds,
        reject,
        RoundEnd::Command
    )
    .is_some());
    assert_eq!(selection.current(), HandshakeDialect::Standard);
    // Do not cycle back into already-tried dialects.
    assert!(next_auto_probe_delay(
        &mut selection,
        &mut tried,
        &mut rounds,
        reject,
        RoundEnd::Command
    )
    .is_none());
}

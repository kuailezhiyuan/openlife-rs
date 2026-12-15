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
    assert!(send(MEDIA_DATA, vec![1, 2]).is_err());
}

#[test]
fn parses_usb_aoa_retry_and_discover_args() {
    assert_eq!(
        parse_args(["--usb", "--aoa", "--retry"].into_iter().map(String::from)).unwrap(),
        Target::Usb {
            serial: None,
            allow_aoa_switch: true,
            baidu_identity: false,
            retry: true,
            strict_auth: true,
            trace: false,
        }
    );
    assert_eq!(
        parse_args(
            ["--usb", "--aoa-baidu", "--lenient-auth", "--trace"]
                .into_iter()
                .map(String::from)
        )
        .unwrap(),
        Target::Usb {
            serial: None,
            allow_aoa_switch: true,
            baidu_identity: true,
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
            baidu_identity: false,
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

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
    assert_eq!(
        parse_args(std::iter::empty::<String>()).unwrap(),
        Target::Usb {
            serial: None,
            allow_aoa_switch: true,
            retry: true,
            strict_auth: true,
            trace: false,
        }
    );
    let base = parse_args(["--lenient-auth", "--trace"].into_iter().map(String::from)).unwrap();
    assert_eq!(
        base,
        Target::Usb {
            serial: None,
            allow_aoa_switch: true,
            retry: true,
            strict_auth: false,
            trace: true,
        }
    );
    assert_eq!(
        resolve_target(&base, Some("discover"), None).unwrap(),
        Target::Discover {
            strict_auth: false,
            trace: true,
        }
    );
    assert_eq!(
        resolve_target(&base, Some("tcp"), Some("192.168.1.20")).unwrap(),
        Target::Tcp {
            ip: "192.168.1.20".parse().unwrap(),
            strict_auth: false,
            trace: true,
        }
    );
    assert!(resolve_target(&base, Some("tcp"), Some("")).is_err());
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

#[test]
fn parses_honda_sample_and_tbt_commands() {
    assert_eq!(parse_sample(None), Some(HuSample::Generic));
    assert_eq!(parse_sample(Some("generic")), Some(HuSample::Generic));
    assert_eq!(
        parse_sample(Some("honda-20772104")),
        Some(HuSample::Honda20772104)
    );
    assert_eq!(parse_sample(Some("unknown")), None);

    let cfg = build_sample_config(
        HuSample::Honda20772104,
        (4, 1),
        HandshakeDialect::CarWithEncrypted41,
        vec![],
        true,
        true,
        Arc::new(ProbeProgress::default()),
    );
    assert_eq!(cfg.statistics.channel, "20772104");
    assert_eq!(cfg.statistics.version_name, "1.1.0");
    assert!(cfg.device.brand.is_empty());
    assert!(cfg.device.model.is_empty());
    assert_eq!(cfg.video.width, 1024);
    assert_eq!(cfg.video.height, 768);
    assert!(cfg.query_data_subscribe_before_info);

    match parse_ws_command(r#"{"kind":"tbt","action":"query"}"#, None).unwrap() {
        Command::Raw { service_type, body } => {
            assert_eq!(service_type, HU_DATA_SUBSCRIBE);
            assert_eq!(proto::decode_data_subscribe(&body), vec![0]);
        }
        other => panic!("unexpected {other:?}"),
    }
    match parse_ws_command(r#"{"kind":"tbt","action":"start"}"#, None).unwrap() {
        Command::Raw { service_type, body } => {
            assert_eq!(service_type, HU_DATA_SUBSCRIBE_START);
            assert_eq!(proto::decode_data_subscribe(&body), vec![0]);
        }
        other => panic!("unexpected {other:?}"),
    }
    match parse_ws_command(r#"{"kind":"tbt","action":"stop"}"#, None).unwrap() {
        Command::Raw { service_type, body } => {
            assert_eq!(service_type, HU_DATA_SUBSCRIBE_STOP);
            assert_eq!(proto::decode_data_subscribe(&body), vec![0]);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn timeline_records_navi_burst_empty_road_voice_packets_and_redacts_secrets() {
    use openlife_hu::{TraceDirection, TraceEntry};
    use openlife_proto::{NextTurn, TurnDetail};

    let mut store = timeline::TimelineStore::default();
    store.reset(timeline::TimelineMeta {
        session_id: 1,
        clock: "monotonic_session_start_us",
        sample: "honda-20772104".into(),
        version: "4.1".into(),
        notes: "test".into(),
        ended_at_us: None,
        dropped: 0,
    });

    // Redacted device info & AES seed
    store.push(&TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 100,
        channel: 1,
        service_type: MD_INFO,
        timestamp_ms: None,
        body: b"secret-phone-model".to_vec(),
    });
    store.push(&TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 200,
        channel: 1,
        service_type: MD_AES_SEED,
        timestamp_ms: None,
        body: b"secret-aes-seed".to_vec(),
    });

    // Rapid NAVI=1->2->1->2->1 sequence
    for (idx, state) in [1, 2, 1, 2, 1].into_iter().enumerate() {
        store.push(&TraceEntry {
            direction: TraceDirection::Rx,
            at_us: 1_000 + (idx as u64) * 50,
            channel: 1,
            service_type: MODULE_STATUS,
            timestamp_ms: None,
            body: proto::module_status(2, state),
        });
    }

    // NEXT_TURN with empty road_name
    let turn = NextTurn {
        action: 1,
        next_turn: 2,
        road_name: String::new(),
        total_distance: 500,
        remaining_distance: 200,
        detail: TurnDetail::TimeSeconds(45),
    };
    store.push(&TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 2_000,
        channel: 1,
        service_type: NEXT_TURN,
        timestamp_ms: None,
        body: turn.encode(),
    });

    // Ch4 TTS burst interrupted mid-prompt -> Ch5 VR mic & stop
    store.push(&TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 3_000,
        channel: 4,
        service_type: NAVI_TTS_INIT,
        timestamp_ms: None,
        body: proto::media_init(16_000, 1),
    });
    store.push(&TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 3_100,
        channel: 4,
        service_type: NAVI_TTS_DATA,
        timestamp_ms: Some(111),
        body: vec![0xAA; 640],
    });
    store.push(&TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 3_200,
        channel: 4,
        service_type: NAVI_TTS_DATA,
        timestamp_ms: Some(131),
        body: vec![0xBB; 320],
    });
    store.push(&TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 3_250,
        channel: 4,
        service_type: NAVI_TTS_INTERRUPT,
        timestamp_ms: None,
        body: vec![],
    });
    store.push(&TraceEntry {
        direction: TraceDirection::Tx,
        at_us: 3_300,
        channel: 6,
        service_type: TOUCH_HARD_KEY,
        timestamp_ms: None,
        body: InputEvent::Key(33).encode(),
    });
    store.push(&TraceEntry {
        direction: TraceDirection::Tx,
        at_us: 3_400,
        channel: 5,
        service_type: VR_MIC_DATA,
        timestamp_ms: None,
        body: vec![0xCC; 640],
    });
    store.finish(Some(3_500));

    let json = serde_json::to_string(&store).unwrap();
    assert!(!json.contains("secret-phone-model"));
    assert!(!json.contains("secret-aes-seed"));

    // Verify NAVI=1..1 seq order & microsecond timestamps
    let navi_states: Vec<i64> = store.events[2..7]
        .iter()
        .map(|e| {
            e.fields.as_ref().unwrap()["modules"][0]["state"]
                .as_i64()
                .unwrap()
        })
        .collect();
    assert_eq!(navi_states, vec![1, 2, 1, 2, 1]);
    assert_eq!(store.events[2].seq, 3);

    // Verify empty road_name preserved
    let turn_ev = &store.events[7];
    assert_eq!(turn_ev.fields.as_ref().unwrap()["road_name"], "");
    assert_eq!(turn_ev.fields.as_ref().unwrap()["action"], 1);

    // Verify TTS DATA first/last packet markers, timestamp_ms, len
    let tts_first = &store.events[9];
    assert_eq!(tts_first.packet_pos, Some("first"));
    assert_eq!(tts_first.timestamp_ms, Some(111));
    assert_eq!(tts_first.len, 640);
    let tts_last = &store.events[10];
    assert_eq!(tts_last.packet_pos, Some("last"));
    assert_eq!(tts_last.timestamp_ms, Some(131));
    assert_eq!(tts_last.len, 320);

    // Verify Voice key & single mic packet marker
    assert_eq!(
        store.events[12].fields.as_ref().unwrap()["key_name"],
        "KEY_VR_START"
    );
    assert_eq!(store.events[13].packet_pos, Some("single"));
}

#[test]
fn parses_vehicle_telemetry_ws_commands() {
    match parse_ws_command(r#"{"kind":"vehicle","speed":88}"#, None).unwrap() {
        Command::Vehicle(VehicleData::Speed(s)) => {
            assert_eq!(s.speed, 88);
            assert!(s.timestamp_ms.is_some());
        }
        other => panic!("expected speed command, got {other:?}"),
    }
    assert!(parse_ws_command(r#"{"kind":"vehicle","speed":500}"#, None).is_err());

    assert!(matches!(
        parse_ws_command(r#"{"kind":"vehicle","gear":4}"#, None).unwrap(),
        Command::Gear(4)
    ));

    match parse_ws_command(r#"{"kind":"vehicle","lat":31.23,"lon":121.47}"#, None).unwrap() {
        Command::Vehicle(VehicleData::Gps(gps)) => {
            assert_eq!(gps.antenna_state, 1);
            assert_eq!(gps.latitude, 31_230_000);
            assert_eq!(gps.longitude, 121_470_000);
        }
        other => panic!("expected gps command, got {other:?}"),
    }
}

#[test]
fn formats_control_events_for_simulator_ui() {
    use openlife_proto::{NextTurn, Track, TurnDetail};

    let turn = NextTurn {
        action: 1,
        next_turn: 3,
        road_name: "世纪大道".into(),
        total_distance: 2400,
        remaining_distance: 180,
        detail: TurnDetail::Icon(vec![0x89, b'P', b'N', b'G']),
    };
    let hud_json = control_event_json(&openlife_proto::Message {
        service_type: NEXT_TURN,
        timestamp_ms: None,
        body: turn.encode(),
    });
    assert_eq!(hud_json["control"]["hud"]["roadName"], "世纪大道");
    assert_eq!(hud_json["control"]["hud"]["remainingDistance"], 180);
    assert_eq!(hud_json["control"]["hud"]["iconBase64"], "iVBORw==");

    let media_json = control_event_json(&openlife_proto::Message {
        service_type: MEDIA_INFO,
        timestamp_ms: None,
        body: proto::media_info(
            &Track {
                source: None,
                song: Some("夜曲".into()),
                artist: Some("周杰伦".into()),
                album: Some("十一月的萧邦".into()),
                duration_s: Some(226),
            },
            &[1, 2, 3],
            "qqmusic",
        ),
    });
    assert_eq!(media_json["control"]["media"]["song"], "夜曲");
    assert_eq!(media_json["control"]["media"]["artist"], "周杰伦");
    assert_eq!(media_json["control"]["media"]["albumArtBase64"], "AQID");

    let mod_json = control_event_json(&openlife_proto::Message {
        service_type: MODULE_STATUS,
        timestamp_ms: None,
        body: proto::module_statuses(&[(2, 1)]),
    });
    assert_eq!(mod_json["control"]["modules"][0]["moduleName"], "navi");
    assert_eq!(mod_json["control"]["modules"][0]["stateName"], "running");
}

#[tokio::test]
async fn bind_loopback_increments_port_when_busy_and_checks_origin() {
    let busy = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let busy_port = busy.local_addr().unwrap().port();
    let (listener, chosen_port) = bind_loopback(busy_port, 10).await.unwrap();
    assert!(chosen_port > busy_port);
    assert!(chosen_port <= busy_port + 10);
    drop(listener);
    drop(busy);

    assert!(is_allowed_origin(Some(b"http://127.0.0.1:8081"), 8081));
    assert!(is_allowed_origin(Some(b"http://localhost:8081"), 8081));
    assert!(!is_allowed_origin(Some(b"http://127.0.0.1:8080"), 8081));
    assert!(!is_allowed_origin(None, 8081));
}

#[test]
fn formats_trace_and_usb_logs_for_live_console() {
    let usb = usb_log_json(&UsbLog {
        level: UsbLogLevel::Success,
        message: "发现 Android 设备".into(),
    });
    assert_eq!(usb.0["log"]["text"], "[+] 发现 Android 设备");
    assert_eq!(usb.0["log"]["cls"], "log-mod");

    let ver = TraceEntry {
        direction: TraceDirection::Tx,
        at_us: 100,
        channel: 1,
        service_type: HU_PROTOCOL_VERSION,
        timestamp_ms: None,
        body: proto::protocol_version(4, 1),
    };
    let (ver_json, _) = trace_log_json(&ver).unwrap();
    assert_eq!(ver_json["log"]["cls"], "log-tx");
    assert!(ver_json["log"]["text"]
        .as_str()
        .unwrap()
        .contains("-> 发送: MSG_CMD_HU_PROTOCOL_VERSION v4.1 (ID: 98305)"));

    let mod_rx = TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 200,
        channel: 1,
        service_type: MODULE_STATUS,
        timestamp_ms: None,
        body: proto::module_statuses(&[(2, 0)]),
    };
    let (mod_json, _) = trace_log_json(&mod_rx).unwrap();
    assert_eq!(mod_json["log"]["cls"], "log-mod");
    assert!(mod_json["log"]["text"]
        .as_str()
        .unwrap()
        .contains("<- [模块状态]"));

    let video_rx = TraceEntry {
        direction: TraceDirection::Rx,
        at_us: 300,
        channel: 2,
        service_type: VIDEO_DATA,
        timestamp_ms: Some(1),
        body: vec![0, 0, 0, 1],
    };
    assert!(trace_log_json(&video_rx).is_none());
}

#[test]
fn live_log_filters_touch_streams_but_keeps_discrete_controls() {
    for (service_type, frequent) in [
        (TOUCH_ACTION, true),
        (TOUCH_ACTION_MOVE, true),
        (TOUCH_MULTI, true),
        (TOUCH_POINTER_DOWN, true),
        (TOUCH_HARD_KEY, false),
        (TOUCH_SINGLE_CLICK, false),
        (TOUCH_LONG_PRESS, false),
    ] {
        let entry = TraceEntry {
            direction: TraceDirection::Tx,
            at_us: 100,
            channel: 6,
            service_type,
            timestamp_ms: None,
            body: vec![],
        };
        let (msg, _) = trace_log_json(&entry).unwrap();
        assert_eq!(msg["log"]["frequent"], frequent, "{service_type:#x}");
    }
}

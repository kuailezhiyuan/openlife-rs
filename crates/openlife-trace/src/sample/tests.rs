use super::*;

fn control(service_type: u32, body: Vec<u8>) -> Message {
    Message {
        service_type,
        body,
        timestamp_ms: None,
    }
}

#[test]
fn raw_control_capture_survives_retries_but_never_includes_projection_or_ch5() {
    let capture = Handshake::default();
    assert!(capture.export().is_none());
    for service in [
        id::VR_MIC_DATA,
        id::VR_DATA,
        id::NAVI_TTS_DATA,
        id::MEDIA_DATA,
        id::VIDEO_DATA,
        id::NEXT_TURN,
        id::ASSISTANT_GUIDE,
        id::MEDIA_INFO,
        id::MEDIA_PROGRESS_BAR,
        id::HU_CAR_GPS,
        id::HU_GEAR_INFO,
        id::HU_CAR_DATA_GEAR,
        0x10014,
        0x10040,
        0x18041,
        0x1804e,
    ] {
        capture.observe(false, &control(service, vec![9]));
    }
    assert!(capture.export().is_none());
    capture.observe(false, &control(id::HU_PROTOCOL_VERSION, vec![8, 2, 16, 0]));
    capture.observe(true, &control(id::MATCH_STATUS, vec![8, 1]));
    capture.observe(false, &control(id::HU_INFO, vec![0xff, 0, 0x10]));
    capture.observe(false, &control(id::HU_PROTOCOL_VERSION, vec![8, 2, 16, 0]));
    let value = capture.export().unwrap();
    let frames = value["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 4);
    assert_eq!(frames[0]["at_us"], 0);
    assert_eq!(frames[0]["direction"], "hu_to_md");
    assert_eq!(frames[1]["direction"], "md_to_hu");
    assert_eq!(frames[2]["payload_hex"], "ff0010");
    assert_eq!(frames[3]["payload_hex"], "08021000");
    assert_eq!(frames[3]["id"], id::HU_PROTOCOL_VERSION);
    assert_eq!(value["omitted"], 0);
    assert_eq!(capture.export().unwrap(), value);
}

#[test]
fn unknown_control_extensions_survive_raw_export_until_reset() {
    let capture = Handshake::default();
    let mut extension = control(0x19999, vec![0, 0xab, 0xff]);
    extension.timestamp_ms = Some(42);
    capture.observe(false, &extension);
    assert_eq!(
        capture.export().unwrap(),
        json!({
            "schema": 1, "kind": "carlife_handshake", "omitted": 0,
            "frames": [{
                "at_us": 0, "direction": "hu_to_md", "channel": 1,
                "id": 0x19999, "timestamp_ms": 42, "payload_hex": "00abff"
            }]
        })
    );
    capture.reset();
    assert!(capture.export().is_none());
}

#[test]
fn download_keeps_first_frames_and_reports_record_and_byte_limits() {
    let capture = Handshake::default();
    for _ in 0..4 {
        capture.observe(false, &control(id::HU_INFO, vec![0x81; PAYLOAD_BUDGET / 3]));
    }
    for _ in 0..MAX_RECORDS {
        capture.observe(true, &control(id::VIDEO_ENCODER_INIT_DONE, vec![]));
    }
    let sample = capture.export().unwrap();
    assert_eq!(sample["omitted"], 4);
    assert_eq!(sample["frames"].as_array().unwrap().len(), MAX_RECORDS);
    assert!(serde_json::to_vec(&sample).unwrap().len() < 256 * 1024);
}

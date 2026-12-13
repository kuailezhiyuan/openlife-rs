use openlife_proto::auth::{answer_md5_v2, parse_challenge, Challenge};
use openlife_proto::proto::{
    checked_protocol_version, decode_authen_request, decode_protocol_version, device_info, put_int,
    put_str, DeviceInfo, MobileIdentity,
};

fn identity() -> MobileIdentity {
    MobileIdentity {
        device: DeviceInfo {
            os: "Android".into(),
            brand: "OpenXPlay".into(),
            model: "XingGe".into(),
            release: "8.0".into(),
            sdk_int: 26,
            bt_address: "00:11:22:33:44:55".into(),
        },
        sdk: "1".into(),
        manufacturer: "Vendor".into(),
        carlife_version: "8.9.0".into(),
        carlife_type: 1,
    }
}

#[test]
fn mobile_identity_adds_fields_without_changing_the_legacy_message() {
    let mobile = identity();
    assert_eq!(
        mobile.encode(),
        b"\x0a\x07Android\x22\x09OpenXPlay\x6a\x06Vendor\x72\x06XingGe\
          \x9a\x01\x038.0\xa2\x01\x011\xa8\x01\x1a\xba\x01\x1100:11:22:33:44:55\
          \xc2\x01\x058.9.0\xc8\x01\x01"
    );
    assert_eq!(
        device_info(&mobile.device),
        b"\x0a\x07Android\x22\x09OpenXPlay\x72\x06XingGe\
          \x9a\x01\x038.0\xa8\x01\x1a\xba\x01\x1100:11:22:33:44:55"
    );
}

#[test]
fn v2_hashes_the_second_segment_as_utf8_with_the_textual_sdk() {
    let mobile = identity();
    for (value, expected) in [
        ("2.0;abc;ignored", "8e6f8699f77a26d37a4376a0abbf7b8b"),
        ("2.0;日期\0😀", "a48b3d43df136d2f172606f07f358284"),
    ] {
        let mut wire = Vec::new();
        put_str(&mut wire, 1, value);
        let text = decode_authen_request(&wire).unwrap();
        let Challenge::Md5V2 { nonce } = parse_challenge(text).unwrap() else {
            panic!("expected v2 for {value:?}");
        };
        assert_eq!(answer_md5_v2(&mobile, nonce), expected);
    }
}

#[test]
fn v2_uses_the_supplied_identity_verbatim() {
    let mut mobile = identity();
    mobile.device.brand = "品牌".into();
    mobile.device.model = "手机".into();
    mobile.sdk = "01".into();
    assert_eq!(
        answer_md5_v2(&mobile, "abc"),
        "0a14f336929f7e926eec7c172eecaf28"
    );
}

#[test]
fn only_the_exact_v2_prefix_selects_md5_and_requires_a_nonce() {
    assert!(parse_challenge("").is_err());
    for text in [
        "2.0;",
        "2.0;;ignored",
        "abc_4.6.0",
        "2.0",
        "2.00;abc",
        " 2.0;abc",
        "other;2.0;abc",
    ] {
        assert_eq!(parse_challenge(text), Ok(Challenge::Rsa { text }));
    }
    assert_eq!(
        parse_challenge("2.0; a ;b;c"),
        Ok(Challenge::Md5V2 { nonce: " a " })
    );
}

#[test]
fn authentication_requires_one_utf8_field_and_a_complete_body() {
    assert_eq!(decode_authen_request(&[10, 1, b'x', 16, 1]), Some("x"));
    for body in [
        &[][..],
        &[16, 1],
        &[8, 1],
        &[10, 2, b'x'],
        &[10, 1, 0xff],
        &[10, 1, b'x', 10, 1, b'y'],
        &[10, 1, b'x', 8, 1],
        &[10, 1, b'x', 16, 0x80],
        &[10, 1, b'x', 0],
    ] {
        assert_eq!(decode_authen_request(body), None, "{body:?}");
    }
}

#[test]
fn versions_may_arrive_in_either_order_with_unknown_fields() {
    assert_eq!(checked_protocol_version(&[8, 1, 16, 0]), Some((1, 0)));
    assert_eq!(
        checked_protocol_version(&[16, 3, 26, 1, 0, 8, 2]),
        Some((2, 3))
    );
    let mut body = Vec::new();
    put_int(&mut body, 1, i32::MAX);
    put_int(&mut body, 2, i32::MAX);
    assert_eq!(checked_protocol_version(&body), Some((i32::MAX, i32::MAX)));
}

#[test]
fn checked_versions_reject_incomplete_ambiguous_or_out_of_range_fields() {
    for body in [
        &[][..],
        &[8, 1],
        &[16, 0],
        &[8, 0, 16, 1],
        &[8, 1, 16, 0, 8, 1],
        &[8, 1, 16, 0, 16, 2],
        &[10, 0, 8, 1, 16, 0],
        &[8, 1, 16, 0, 21, 0, 0, 0, 0],
        &[8, 1, 16, 0, 26, 1],
        &[8, 1, 16, 0, 0x80],
        &[8, 0x81, 0x80, 0x80, 0x80, 0x10, 16, 0], // 2^32 + 1
        &[8, 1, 16, 0x80, 0x80, 0x80, 0x80, 8],    // 2^31
    ] {
        assert_eq!(checked_protocol_version(body), None, "{body:?}");
    }
    for (major, minor) in [(-1, 0), (1, -1)] {
        let mut body = Vec::new();
        put_int(&mut body, 1, major);
        put_int(&mut body, 2, minor);
        assert_eq!(checked_protocol_version(&body), None);
    }
    assert_eq!(decode_protocol_version(&[8, 1]), (1, 0));
}

#[test]
fn head_unit_messages_match_reference_bytes() {
    use openlife_proto::proto::*;
    assert_eq!(protocol_version(4, 2), [8, 4, 16, 2]);
    assert_eq!(decode_protocol_version_match_status(&[8, 1]), Some(MATCH));
    assert_eq!(decode_protocol_version_match_status(&[8, 1, 16]), None);
    assert_eq!(authen_request("2.0;abc"), b"\x0a\x072.0;abc");
    assert_eq!(decode_authen_response(b"\x0a\x03abc"), Some("abc"));
    // WheelPlay Wire.statistics(), d4398b95.
    let stats = StatisticInfo {
        cuid: "wheelplay",
        version_name: "4.0.0",
        version_code: 16,
        channel: "20029999",
        connect_count: 1,
        ..Default::default()
    };
    assert_eq!(
        statistic_info(&stats),
        b"\x0a\x09wheelplay\x12\x054.0.0\x18\x10\x22\x0820029999\x28\x01\x30\x00\x38\x00"
    );
    assert_eq!(
        feature_configs(&[("VOICE_MIC", 0)]),
        b"\x08\x01\x12\x0d\x0a\x09VOICE_MIC\x10\x00"
    );
}

#[test]
fn hu_checks_the_identity_used_in_the_v2_proof() {
    use openlife_proto::proto::decode_mobile_identity;
    let encoded = identity().encode();
    let decoded = decode_mobile_identity(&encoded).unwrap();
    assert_eq!(decoded.encode(), encoded);
    assert_eq!(
        answer_md5_v2(&decoded, "abc"),
        "8e6f8699f77a26d37a4376a0abbf7b8b"
    );
    assert!(decode_mobile_identity(&device_info(&identity().device)).is_none());
    for tail in [&[0x22, 1, 0xff][..], &[0x72, 0], &[0x80]] {
        assert!(decode_mobile_identity(&[encoded.as_slice(), tail].concat()).is_none());
    }
}

#[test]
fn video_reply_requires_complete_fields_in_range() {
    use openlife_proto::proto::{checked_video_encoder_info, video_encoder_info, VideoEncoderInfo};
    let video = VideoEncoderInfo {
        width: 1280,
        height: 720,
        frame_rate: 30,
    };
    let mut body = video_encoder_info(video);
    assert_eq!(checked_video_encoder_info(&body), Some(video));
    assert_eq!(checked_video_encoder_info(&body[..body.len() - 2]), None);
    body.push(0x80);
    assert_eq!(checked_video_encoder_info(&body), None);
    assert_eq!(
        checked_video_encoder_info(b"\x08\x81\x80\x80\x80\x10\x10\x01\x18\x01"),
        None
    );
}

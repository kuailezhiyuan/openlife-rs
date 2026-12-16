// Independent bytes produced with Python protobuf from 674809/carlife f9522db3
// and MeshHun/carlife_pc_tool's protocol/proto_codec.py.
use openlife_proto::{proto, wire, NextTurn, Track, TurnDetail};
use prost::Message;

#[test]
fn reference_bodies_keep_explicit_defaults() {
    assert_eq!(proto::authen_result(false), [8, 0]);
    assert_eq!(proto::decode_authen_result(&[]), None);
    assert_eq!(proto::decode_authen_result(&[8, 0]), Some(false));
    assert_eq!(
        proto::module_statuses(&[(2, 0), (4, 1)]),
        [8, 2, 18, 4, 8, 2, 16, 0, 18, 4, 8, 4, 16, 1]
    );
    assert_eq!(proto::media_init(16000, 1), [8, 0x80, 0x7d, 16, 1, 24, 16]);
    let track = Track {
        song: Some("你好".into()),
        ..Track::default()
    };
    assert_eq!(proto::media_info(&track, &[], ""),
        b"\x0a\x00\x12\x06\xe4\xbd\xa0\xe5\xa5\xbd\x1a\x00\x22\x00\x2a\x00\x30\x00\x38\x00\x42\x02-1\x48\x02");
    let request = wire::BtHfpRequest {
        command: 5,
        phone_number: None,
        dtmf_code: Some(0),
    };
    assert_eq!(request.encode_to_vec(), [8, 5, 24, 0]);
}

#[test]
fn hud_end_keeps_empty_road_and_the_selected_field_six() {
    let mut turn = NextTurn {
        action: 3,
        next_turn: 24,
        road_name: String::new(),
        total_distance: 0,
        remaining_distance: 0,
        detail: TurnDetail::TimeSeconds(0),
    };
    assert_eq!(turn.encode(), [8, 3, 16, 24, 26, 0, 32, 0, 40, 0, 48, 0]);
    turn.detail = TurnDetail::Icon(b"\x89PNG".to_vec());
    assert_eq!(
        turn.encode(),
        [8, 3, 16, 24, 26, 0, 32, 0, 40, 0, 50, 4, 0x89, 80, 78, 71]
    );
}

#[test]
fn pairing_uses_vehicle_lib_field_numbers() {
    let body = b"\x0a\x01A\x12\x01P\x1a\x01H\x22\x01R\x2a\x00\x32\x01B\x38\x00";
    let pair = wire::BtPairInfo::decode(&body[..]).unwrap();
    assert_eq!(pair.address, "A");
    assert_eq!(pair.pass_key.as_deref(), Some("P"));
    assert_eq!(pair.hash.as_deref(), Some("H"));
    assert_eq!(pair.randomizer.as_deref(), Some("R"));
    assert_eq!(pair.uuid, "");
    assert_eq!(pair.name, "B");
    assert_eq!(pair.status, 0);
    assert_eq!(pair.encode_to_vec(), body);
}

#[test]
fn error_and_gear_require_presence_and_a_complete_body() {
    assert_eq!(proto::decode_error_code(&[10, 0]).as_deref(), Some(""));
    assert_eq!(proto::decode_gear(&[8, 0]), Some(0));
    for body in [&[][..], &[10, 1, 255], &[10, 1, b'E', 128], &[8, 1]] {
        assert_eq!(proto::decode_error_code(body), None);
    }
    for body in [&[][..], &[8, 128], &[8, 0, 128], &[10, 0]] {
        assert_eq!(proto::decode_gear(body), None);
    }
}

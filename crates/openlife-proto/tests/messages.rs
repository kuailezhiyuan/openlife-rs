use openlife_proto::{
    proto::*,
    service, subscription,
    wire::{self, Message as _},
    InputEvent, Track,
};

#[test]
fn the_version_message_round_trips_as_the_two_ints_it_is() {
    let body = [0x08, 0x01, 0x10, 0x00];
    assert_eq!(checked_protocol_version(&body), Some((1, 0)));
}

#[test]
fn the_match_status_body_is_the_field_the_reference_sends() {
    assert_eq!(protocol_version_match_status(MATCH), vec![0x08, 0x01]);
}

#[test]
fn the_media_channel_is_announced_as_the_pcm_it_is() {
    let body = media_init(44_100, 2);
    // Field by field, and nothing else: a body the car's parser cannot read
    // makes the message disappear rather than fail.
    assert_eq!(body, vec![0x08, 0xc4, 0xd8, 0x02, 0x10, 0x02, 0x18, 0x10]);
}

#[test]
fn the_progress_bar_body_is_the_position_and_nothing_else() {
    let body = media_progress_bar(43_500);
    // Field 1, varint: 43 500 is 0x0000A9EC, in three varint bytes.
    assert_eq!(body, vec![0x08, 0xec, 0xd3, 0x02]);
}

#[test]
fn device_info_carries_the_fields_it_was_given_and_nothing_else() {
    let info = DeviceInfo {
        os: "Android".into(),
        brand: "cp2cl".into(),
        model: "cp2cl".into(),
        release: "10".into(),
        sdk_int: 29,
        bt_address: "00:11:22:33:44:55".into(),
    };
    let msg = wire::DeviceInfo::from(&info);
    assert_eq!(msg.os(), "Android");
    assert_eq!(msg.brand(), "cp2cl");
    assert_eq!(msg.model(), "cp2cl");
    assert_eq!(msg.release(), "10");
    assert_eq!(msg.sdk_int, Some(29));
    assert_eq!(msg.bt_address(), "00:11:22:33:44:55");
    assert_eq!(msg.board, None);
}

#[test]
fn an_unset_sdk_int_is_left_out_rather_than_written_as_zero() {
    let body = wire::DeviceInfo::from(&DeviceInfo {
        os: "Android".into(),
        ..DeviceInfo::default()
    });
    assert_eq!(body.sdk_int, None);
}

#[test]
fn the_cars_own_info_is_read_at_the_field_numbers_the_car_uses() {
    // The head unit's half of `CarlifeDeviceInfo`: `manufacturer` at 13
    // rather than our `brand` at 4, which is the one pair that would read
    // as an empty string if the two halves were taken for the same set.
    let info=wire::DeviceInfo::decode(&b"\x0a\x05Linux\x6a\x05Bosch\x72\x04HU-1\x9a\x01\x051.2.3\xba\x01\x11AA:BB:CC:DD:EE:FF\xc2\x01\x05HU-BT"[..]).unwrap();
    assert_eq!(info.os(), "Linux");
    assert_eq!(info.manufacturer(), "Bosch");
    assert_eq!(info.model(), "HU-1");
    assert_eq!(info.release(), "1.2.3");
    assert_eq!(info.bt_address(), "AA:BB:CC:DD:EE:FF");
    assert_eq!(info.version_or_bt_name(), "HU-BT");
}

#[test]
fn a_car_that_leaves_its_info_out_reads_as_empty_strings() {
    let info = wire::DeviceInfo::decode(&[][..]).unwrap();
    assert_eq!(info.os(), "");
    assert_eq!(info.manufacturer(), "");
    assert_eq!(info.model(), "");
}

#[test]
fn the_cars_module_control_is_the_pair_a_status_reports() {
    assert_eq!(
        ModuleControl::decode(&[8, 3, 16, 0]),
        Some(ModuleControl {
            module: MUSIC_MODULE,
            state: MUSIC_IDLE
        })
    );
    assert_eq!(ModuleControl::decode(&[]), None);
}

#[test]
fn the_encoder_info_is_the_same_message_in_both_directions() {
    let asked = video_encoder_info(VideoEncoderInfo {
        width: 1280,
        height: 720,
        frame_rate: 30,
    });
    assert_eq!(
        VideoEncoderInfo::decode(asked.as_slice()).unwrap(),
        VideoEncoderInfo {
            width: 1280,
            height: 720,
            frame_rate: 30
        }
    );
    // 1280 needs two bytes, so the field is longer than a one-byte value.
    assert_eq!(asked[..2], [0x08, 0x80]);
}

#[test]
fn the_authentication_request_is_read_as_the_string_it_is() {
    let body = [0x0a, 0x03, b'A', b'_', b'B'];
    assert_eq!(decode_authen_request(&body), Some("A_B"));
}

#[test]
fn the_authentication_answer_goes_out_as_the_string_field_it_is() {
    let body = authen_response("QUJD");
    assert_eq!(body, vec![0x0a, 0x04, b'Q', b'U', b'J', b'D']);
}

#[test]
fn the_authentication_result_is_a_boolean() {
    assert_eq!(authen_result(true), vec![0x08, 0x01]);
    assert_eq!(decode_authen_result(&authen_result(false)), Some(false));
}

#[test]
fn statistic_info_is_read_field_by_field() {
    let info = wire::StatisticsInfo::decode(
        &b"\x0a\x06cuid-1\x12\x057.0.0\x18\xbc\x05\x22\x0820000000\x28\x03\x30\x01\x38\x84\x07"[..],
    )
    .unwrap();
    assert_eq!(info.cuid, "cuid-1");
    assert_eq!(info.channel, "20000000");
    assert_eq!(info.connect_count, 3);
    assert_eq!(info.connect_time, 900);
}

#[test]
fn the_cars_data_answer_is_read_entry_by_entry() {
    let list = wire::VehicleInfoList::decode(
        &[8, 2, 18, 6, 8, 0, 16, 1, 24, 0, 18, 6, 8, 1, 16, 0, 24, 10][..],
    )
    .unwrap();
    assert_eq!(
        list.entries
            .iter()
            .map(|e| (e.module, e.flag, e.frequency))
            .collect::<Vec<_>>(),
        [(0, Some(1), Some(0)), (1, Some(0), Some(10))]
    );
    assert!(wire::VehicleInfoList::decode(&[][..])
        .unwrap()
        .entries
        .is_empty());
}

#[test]
fn the_subscription_is_a_single_entry_and_not_a_list() {
    assert_eq!(
        car_data_subscribe_start(CAR_DATA_GPS, 1, 0),
        vec![0x08, 0x00, 0x10, 0x01, 0x18, 0x00]
    );
}

#[test]
fn a_position_is_read_in_the_units_the_message_is_defined_in() {
    let gps = wire::Gps {
        antenna_state: Some(u32::MAX.into()),
        latitude: Some(30_317_880),
        longitude: Some(-120_128_094),
        height: Some(456),
        speed: Some(1234),
        heading: Some(900),
        hor_pos_error: Some(35),
        vert_pos_error: Some(20),
        year: Some(2026),
        month: Some(10),
        day: Some(20),
        hour: Some(14),
        minute: Some(33),
        second: Some(57),
        timestamp_ms: Some(1_761_065_637_000),
        ..Default::default()
    };
    assert_eq!(
        CarGps::from(gps),
        CarGps {
            antenna_state: -1,
            latitude: 30_317_880,
            longitude: -120_128_094,
            height: 456,
            speed: 1234,
            heading: 900,
            hor_pos_error: 35,
            vert_pos_error: 20,
            year: 2026,
            month: 10,
            day: 20,
            hour: 14,
            minute: 33,
            second: 57,
            timestamp_ms: 1_761_065_637_000,
        }
    );

    assert_eq!(CarGps::from(wire::Gps::default()), CarGps::default());
}

#[test]
fn the_speed_is_read_as_the_number_and_the_moment_beside_it() {
    let msg = wire::Speed {
        speed: Some(42),
        timestamp_ms: Some(1_761_065_637_000),
    };
    assert_eq!(
        wire::Speed::decode(msg.encode_to_vec().as_slice()).unwrap(),
        msg
    );
    let zero = wire::Speed::decode(&[8, 0][..]).unwrap();
    assert_eq!(zero.speed, Some(0));
    assert_eq!(zero.timestamp_ms, None);
}

#[test]
fn a_touch_action_needs_all_three_numbers() {
    let body = [8, 0, 16, 128, 5, 24, 232, 2];
    assert_eq!(
        InputEvent::decode(service::TOUCH_ACTION, &body),
        Some(InputEvent::Action {
            touch: TouchAction {
                action: 0,
                x: 640,
                y: 360
            },
            second: None
        })
    );
    assert_eq!(InputEvent::decode(service::TOUCH_ACTION, &body[..5]), None);
}

#[test]
fn the_hard_key_is_the_one_scalar_it_is() {
    assert_eq!(
        InputEvent::decode(service::TOUCH_HARD_KEY, &[8, 0x14]),
        Some(InputEvent::Key(0x14))
    );
}

#[test]
fn the_feature_config_list_is_walked_as_the_repeated_field_it_is() {
    let list=wire::FeatureConfigList::decode(&b"\x08\x02\x12\x0d\x0a\x09VOICE_MIC\x10\x00\x12\x1b\x0a\x17AUDIO_TRANSMISSION_MODE\x10\x00"[..]).unwrap();
    assert_eq!(
        list.entries
            .iter()
            .map(|e| (e.key(), e.value))
            .collect::<Vec<_>>(),
        [("VOICE_MIC", Some(0)), ("AUDIO_TRANSMISSION_MODE", Some(0))]
    );
}

#[test]
fn a_negative_int_is_written_sign_extended_the_way_an_int32_is() {
    let out = frame_rate(-1);
    assert_eq!(
        out,
        vec![0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]
    );
}

#[test]
fn a_body_that_stops_mid_field_is_rejected() {
    assert!(wire::DeviceInfo::decode(&b"\x0a\x02ok\x12\x09trunca"[..]).is_err());
}

#[test]
fn the_panel_is_told_the_song_field_by_field() {
    let track = Track {
        song: Some("Reeperbahn".into()),
        artist: Some("Hamburg".into()),
        album: Some("Stadt".into()),
        duration_s: Some(239),
        ..Track::default()
    };
    let body = media_info(&track, &[0xff, 0xd8, 0xff], "1793333674727");

    let msg = wire::MediaInfo::decode(body.as_slice()).unwrap();
    assert_eq!(msg.source, "1793333674727");
    assert_eq!(msg.song, "Reeperbahn");
    assert_eq!(msg.artist, "Hamburg");
    assert_eq!(msg.album, "Stadt");
    assert_eq!(msg.album_art, [0xff, 0xd8, 0xff]);
    assert_eq!(msg.duration, 239);
    assert_eq!(msg.playlist_num, 0);
    assert_eq!(msg.song_id, SONG_ID_NONE);
    assert_eq!(msg.mode, PLAYMODE_REPEATE_ALL);
}

#[test]
fn the_source_says_when_the_message_was_built() {
    let stamp = source_stamp();
    assert_eq!(stamp.len(), 13, "{stamp}");
    assert!(stamp.bytes().all(|b| b.is_ascii_digit()), "{stamp}");
}

#[test]
fn a_song_with_nothing_said_about_it_still_carries_every_field() {
    let body = media_info(
        &Track {
            song: Some("Only".into()),
            ..Track::default()
        },
        &[],
        "1",
    );
    assert_eq!(
        body,
        vec![
            0x0a, 0x01, b'1', // source
            0x12, 0x04, b'O', b'n', b'l', b'y', // song
            0x1a, 0x00, // artist
            0x22, 0x00, // album
            0x2a, 0x00, // albumArt
            0x30, 0x00, // duration
            0x38, 0x00, // playlistNum
            0x42, 0x02, b'-', b'1', // songId
            0x48, 0x02, // mode
        ]
    );
}

#[test]
fn the_cover_goes_out_as_the_bytes_the_phone_sent() {
    let art = vec![0xab; 200];
    let body = media_info(
        &Track {
            song: Some("Song".into()),
            ..Track::default()
        },
        &art,
        "1",
    );
    assert_eq!(
        wire::MediaInfo::decode(body.as_slice()).unwrap().album_art,
        art
    );
    // The four strings, then the cover's: a tag of its own and a length that
    // no longer fits in one byte's worth of value.
    assert_eq!(body[13], 0x2a);
    assert_eq!(body[14], 0xc8);
}

#[test]
fn the_module_state_goes_out_as_the_list_the_car_reads_it_as() {
    assert_eq!(
        module_status(MUSIC_MODULE, MUSIC_RUNNING),
        [8, 1, 18, 4, 8, 3, 16, 1]
    );
}

#[test]
fn the_modules_at_rest_are_the_four_this_device_has() {
    let body = modules_at_rest();

    let list = wire::ModuleStatusList::decode(body.as_slice()).unwrap();
    assert_eq!(list.count, 4);
    let listed = list
        .entries
        .iter()
        .map(|e| (e.module.unwrap(), e.state.unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        vec![
            (PHONE_MODULE, MODULE_IDLE),
            (NAVI_MODULE, NAVI_IDLE),
            (MUSIC_MODULE, MUSIC_IDLE),
            (VR_MODULE, MODULE_IDLE),
        ]
    );
}

#[test]
fn the_subscribed_data_is_the_list_of_modules_both_ways() {
    let asked = [8, 2, 18, 2, 8, 0, 18, 2, 8, 1];
    let answer = data_subscribe_done(&[(0, true), (1, false)]);
    for bytes in [asked.as_slice(), answer.as_slice()] {
        assert_eq!(
            subscription::decode(bytes)
                .unwrap()
                .iter()
                .map(|e| e.module)
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }
    assert_eq!(
        wire::SubscriptionList::decode(answer.as_slice())
            .unwrap()
            .count,
        Some(2)
    );
}

use openlife_proto::vehicle::{Acceleration, Gps, Gyroscope, Oil, Speed, VehicleData};

// Literal service IDs and protobuf fields from 674809/carlife
// f9522db31a5244b89a2f3f555b2e0ad882b48674. Neither direction uses the other
// to build its expected result.
fn check(service: u32, message: VehicleData, body: &[u8]) {
    assert_eq!(message.service_type(), service);
    assert_eq!(message.encode(), body);
    assert_eq!(VehicleData::decode(service, body), Some(message));
}

fn check_required(service: u32, message: VehicleData, fields: &[&[u8]]) -> Vec<u8> {
    let body = fields.concat();
    check(service, message, &body);
    for i in 0..fields.len() {
        let mut missing = fields.to_vec();
        missing.remove(i);
        assert_eq!(
            VehicleData::decode(service, &missing.concat()),
            None,
            "service {service:#x} accepted missing field {}",
            i + 1
        );
    }
    body
}

#[test]
fn signed_speed_and_presence_of_zero_timestamp() {
    let speed = Speed {
        speed: -1,
        timestamp_ms: None,
    };
    let mut body = check_required(
        0x1800f,
        VehicleData::Speed(speed),
        &[&[
            0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
        ]],
    );
    body.extend([0x10, 0]);
    check(
        0x1800f,
        VehicleData::Speed(Speed {
            timestamp_ms: Some(0),
            ..speed
        }),
        &body,
    );
}

#[test]
fn gps_has_24_required_fields_and_a_uint64_timestamp() {
    let gps = Gps {
        antenna_state: u32::MAX,
        signal_quality: 2,
        latitude: -3,
        longitude: -4,
        height: -5,
        speed: 6,
        heading: 7,
        year: 2026,
        month: 9,
        day: 10,
        hour: 11,
        minute: 12,
        second: 13,
        fix: 14,
        hdop: 15,
        pdop: 16,
        vdop: 17,
        sats_used: 18,
        sats_visible: 19,
        hor_pos_error: 20,
        vert_pos_error: 21,
        north_speed: -22,
        east_speed: -23,
        vert_speed: -24,
        timestamp_ms: None,
    };
    let mut body = check_required(
        0x18010,
        VehicleData::Gps(gps),
        &[
            &[0x08, 0xff, 0xff, 0xff, 0xff, 0x0f],
            &[0x10, 2],
            &[
                0x18, 0xfd, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
            &[
                0x20, 0xfc, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
            &[
                0x28, 0xfb, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
            &[0x30, 6],
            &[0x38, 7],
            &[0x40, 0xea, 0x0f],
            &[0x48, 9],
            &[0x50, 10],
            &[0x58, 11],
            &[0x60, 12],
            &[0x68, 13],
            &[0x70, 14],
            &[0x78, 15],
            &[0x80, 1, 16],
            &[0x88, 1, 17],
            &[0x90, 1, 18],
            &[0x98, 1, 19],
            &[0xa0, 1, 20],
            &[0xa8, 1, 21],
            &[
                0xb0, 1, 0xea, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
            &[
                0xb8, 1, 0xe9, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
            &[
                0xc0, 1, 0xe8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
        ],
    );
    body.extend([
        0xc8, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
    ]);
    check(
        0x18010,
        VehicleData::Gps(Gps {
            timestamp_ms: Some(u64::MAX),
            ..gps
        }),
        &body,
    );

    // Field 1 is uint32. Increasing the last byte puts it outside that range.
    body[5] = 0x10;
    assert_eq!(VehicleData::decode(0x18010, &body), None);
}

#[test]
fn gyroscope_has_a_signed_type_before_its_little_endian_doubles() {
    let gyro = Gyroscope {
        gyro_type: -2,
        x: 1.5,
        y: -2.25,
        z: 0.5,
        timestamp_ms: None,
    };
    let mut body = check_required(
        0x18011,
        VehicleData::Gyroscope(gyro),
        &[
            &[
                0x08, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
            &[0x11, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f],
            &[0x19, 0, 0, 0, 0, 0, 0, 0x02, 0xc0],
            &[0x21, 0, 0, 0, 0, 0, 0, 0xe0, 0x3f],
        ],
    );
    body.extend([0x28, 0x80, 1]);
    check(
        0x18011,
        VehicleData::Gyroscope(Gyroscope {
            timestamp_ms: Some(128),
            ..gyro
        }),
        &body,
    );
}

#[test]
fn acceleration_starts_with_a_double() {
    let acceleration = Acceleration {
        x: -1.0,
        y: 0.0,
        z: 3.25,
        timestamp_ms: None,
    };
    let mut body = check_required(
        0x18012,
        VehicleData::Acceleration(acceleration),
        &[
            &[0x09, 0, 0, 0, 0, 0, 0, 0xf0, 0xbf],
            &[0x11, 0, 0, 0, 0, 0, 0, 0, 0],
            &[0x19, 0, 0, 0, 0, 0, 0, 0x0a, 0x40],
        ],
    );
    body.extend([0x20, 42]);
    check(
        0x18012,
        VehicleData::Acceleration(Acceleration {
            timestamp_ms: Some(42),
            ..acceleration
        }),
        &body,
    );
    // A complete varint cannot stand in for the required fixed64 X axis.
    body.splice(..9, [0x08, 0]);
    assert_eq!(VehicleData::decode(0x18012, &body), None);
}

#[test]
fn oil_warning_distinguishes_absent_false_and_true() {
    let oil = Oil {
        level: 0,
        range: 300,
        low_fuel_warning: None,
    };
    let body = check_required(
        0x18013,
        VehicleData::Oil(oil),
        &[&[0x08, 0], &[0x10, 0xac, 2]],
    );
    for (value, byte) in [(false, 0), (true, 1)] {
        let mut present = body.clone();
        present.extend([0x18, byte]);
        check(
            0x18013,
            VehicleData::Oil(Oil {
                low_fuel_warning: Some(value),
                ..oil
            }),
            &present,
        );
    }
}

#[test]
fn unknown_service_is_not_vehicle_data() {
    assert_eq!(VehicleData::decode(0, &[0x08, 0]), None);
}

#[test]
fn malformed_wire_is_rejected_even_after_the_required_field() {
    for body in [
        &[0x0a, 1, 37][..],         // bytes instead of speed
        &[0x08, 37, 0x10, 0x80],    // unfinished timestamp
        &[0x08, 37, 0x1e],          // reserved wire type
        &[0x08, 37, 0x19, 1, 2, 3], // truncated fixed64
    ] {
        assert_eq!(VehicleData::decode(0x1800f, body), None, "{body:x?}");
    }
}

use openlife_proto::{
    frame::{self, Channel7Mode, Chunk, CMD, VEHICLE},
    service::{NAVI_ASSISTANT_INFO, NEXT_TURN},
    transport::{Multiplexed, Receiver, Sender, Transport},
};
use std::io::ErrorKind;

#[tokio::test]
async fn vehicle_header_uses_timestamp_and_preserves_command_service_number() {
    let bytes = [0, 0, 0, 2, 0, 0, 0, 31, 0, 1, 0x80, 0x0f, 8, 37];
    let mut stream = bytes.as_slice();
    let chunk = frame::read_inner(&mut stream, VEHICLE)
        .await
        .unwrap()
        .unwrap();
    let message = frame::decode(VEHICLE, &chunk.body).unwrap();
    assert_eq!(message.service_type, 0x1800f);
    assert_eq!(message.timestamp_ms, Some(31));
    assert_eq!(message.body, [8, 37]);
    assert!(frame::read_inner(&mut stream, VEHICLE)
        .await
        .unwrap()
        .is_none());
    let (local, remote) = tokio::io::duplex(3);
    let (mut rx, _tx) = Multiplexed(local).split();
    let (_rx, mut tx) = Multiplexed(remote).split();
    let (written, received) = tokio::join!(tx.send(chunk), rx.recv());
    written.unwrap();
    let chunk = received.unwrap().unwrap();
    assert_eq!(chunk.channel, VEHICLE);
    assert_eq!(chunk.body, bytes);
}

#[tokio::test]
async fn malformed_headers_and_truncated_bodies_are_not_eof() {
    let mut oversized = &[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 1, 0x80, 0x10][..];
    assert_eq!(
        frame::read_inner(&mut oversized, VEHICLE)
            .await
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
    let bytes = frame::encode(CMD, 0x18001, 0, &[8, 3]);
    for n in 1..bytes.len() {
        assert_eq!(
            frame::read_inner(&mut &bytes[..n], CMD)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::UnexpectedEof
        );
    }
    let mut bad = Chunk {
        channel: VEHICLE,
        body: frame::encode(VEHICLE, 0x18001, 0, &[]),
    };
    assert!(frame::validate_inner(bad.channel, &bad.body).is_err());
    bad.body = frame::encode(VEHICLE, 0x18010, 0, &[]);
    bad.body.push(0);
    assert!(frame::validate_inner(bad.channel, &bad.body).is_err());
}

#[tokio::test]
async fn channel7_data8_uses_eight_byte_header_for_cmd_and_vehicle_services() {
    for service in [NEXT_TURN, NAVI_ASSISTANT_INFO] {
        let wire = frame::encode_for(VEHICLE, Channel7Mode::Data8, service, 999, &[8, 3]);
        assert_eq!(wire.len(), 8 + 2);
        assert_eq!(&wire[..4], &[0, 2, 0, 0]);
        frame::validate_inner_for(VEHICLE, Channel7Mode::Data8, &wire).unwrap();

        let mut stream = wire.as_slice();
        let chunk = frame::read_inner_for(&mut stream, VEHICLE, Channel7Mode::Data8)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(chunk.channel, VEHICLE);
        let msg = frame::decode_for(VEHICLE, Channel7Mode::Data8, &chunk.body).unwrap();
        assert_eq!(msg.service_type, service);
        assert_eq!(msg.timestamp_ms, None);
        assert_eq!(msg.body, [8, 3]);
    }

    // Standard Vehicle12 mode continues to reject NEXT_TURN on channel 7.
    let v12_bad = frame::encode(VEHICLE, NEXT_TURN, 0, &[8, 3]);
    assert!(frame::validate_inner(VEHICLE, &v12_bad).is_err());
}

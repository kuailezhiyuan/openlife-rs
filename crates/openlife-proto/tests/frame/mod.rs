use super::*;
use tokio::io::AsyncWriteExt;

#[test]
fn the_command_channel_has_an_eight_byte_header_and_a_sixteen_bit_length() {
    let message = encode(CMD, 0x0001_0002, 0, &[0x08, 0x01]);
    assert_eq!(message.len(), 8 + 2);
    assert_eq!(&message[..2], &[0x00, 0x02]);
    assert_eq!(&message[2..4], &[0x00, 0x00]);
    assert_eq!(&message[4..8], &0x0001_0002u32.to_be_bytes());
}

#[test]
fn the_video_channel_has_a_twelve_byte_header_and_a_thirty_two_bit_length() {
    let message = encode(VIDEO, 0x0002_0001, 1234, &[1, 2, 3]);
    assert_eq!(message.len(), 12 + 3);
    assert_eq!(&message[..4], &3u32.to_be_bytes());
    assert_eq!(&message[4..8], &1234u32.to_be_bytes());
    assert_eq!(&message[8..12], &0x0002_0001u32.to_be_bytes());
}

#[test]
fn a_message_survives_a_round_trip_with_its_timestamp() {
    let message = encode(VIDEO, 0x0002_0002, 99, &[]);
    let decoded = decode(VIDEO, &message).expect("it decodes");
    assert_eq!(decoded.timestamp_ms, Some(99));
    assert_eq!(decoded.service_type, 0x0002_0002);
    assert!(decoded.body.is_empty());

    let message = encode(CMD, 0x0001_0051, 0, &[]);
    let decoded = decode(CMD, &message).expect("it decodes");
    assert_eq!(decoded.timestamp_ms, None);
    assert_eq!(decoded.service_type, 0x0001_0051);
}

#[test]
fn the_timestamp_is_ignored_on_the_command_channel_but_still_parsed() {
    // The reserved half-word is not always filled by the other end; nothing
    // here reads it, so a non-zero value must not upset the body length.
    let mut message = encode(CMD, 0x0001_0004, 0, &[7]);
    message[2] = 0xff;
    let decoded = decode(CMD, &message).expect("it decodes");
    assert_eq!(decoded.body, vec![7]);
}

#[test]
fn the_car_is_the_end_whose_messages_carry_the_top_bit() {
    assert!(from_car(0x0001_8001));
    assert!(!from_car(0x0001_0002));
    // Sent by the car with the bit clear, per the library's own exception.
    assert!(from_car(0x0001_0029));
    assert!(from_car(0x0001_0032));
}

#[tokio::test]
async fn a_chunk_arrives_whole_when_the_pipe_hands_it_over_in_pieces() {
    let (mut car, mut device) = tokio::io::duplex(64);
    let message = encode(CMD, 0x0001_0002, 0, &[8, 1]);
    let head = outer_head(CMD, message.len());

    let writer = tokio::spawn(async move {
        // A byte at a time, the way a bulk transfer does not, but a reader
        // that only ever got one piece must still assemble the whole thing.
        for byte in head.iter().chain(message.iter()) {
            car.write_all(&[*byte]).await.unwrap();
            tokio::task::yield_now().await;
        }
        drop(car);
    });

    let chunk = read_chunk(&mut device).await.unwrap().expect("a chunk");
    assert_eq!(chunk.channel, CMD);
    assert_eq!(decode(CMD, &chunk.body).unwrap().service_type, 0x0001_0002);
    writer.await.unwrap();
}

#[tokio::test]
async fn two_chunks_in_one_write_are_read_apart() {
    let (mut car, mut device) = tokio::io::duplex(64);
    let mut both = Vec::new();
    for service_type in [0x0001_8001u32, 0x0001_8003] {
        let message = encode(CMD, service_type, 0, &[]);
        both.extend_from_slice(&outer_head(CMD, message.len()));
        both.extend_from_slice(&message);
    }
    car.write_all(&both).await.unwrap();

    for expected in [0x0001_8001u32, 0x0001_8003] {
        let chunk = read_chunk(&mut device).await.unwrap().expect("a chunk");
        assert_eq!(decode(CMD, &chunk.body).unwrap().service_type, expected);
    }
}

#[tokio::test]
async fn a_truncated_chunk_is_an_error_rather_than_a_short_message() {
    let (mut car, mut device) = tokio::io::duplex(64);
    let message = encode(CMD, 0x0001_0002, 0, &[8, 1]);
    let head = outer_head(CMD, message.len());
    car.write_all(&head).await.unwrap();
    car.write_all(&message[..3]).await.unwrap();
    drop(car);

    let error = read_chunk(&mut device).await.expect_err("an error");
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn a_channel_that_does_not_exist_is_refused_before_anything_is_read() {
    let (mut car, mut device) = tokio::io::duplex(64);
    car.write_all(&outer_head(9, 12)).await.unwrap();
    let error = read_chunk(&mut device).await.expect_err("an error");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn an_empty_pipe_is_the_end_and_not_an_error() {
    let (car, mut device) = tokio::io::duplex(64);
    drop(car);
    assert!(read_chunk(&mut device).await.unwrap().is_none());
}

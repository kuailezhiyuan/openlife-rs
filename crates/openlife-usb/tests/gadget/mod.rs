use super::*;

use openlife_proto::frame;

/// A reader holding a queue that can be filled the way the reading thread
/// fills it.
fn fed(pieces: Vec<Vec<u8>>) -> Arrivals {
    let (tx, pieces_rx) = mpsc::channel(pieces.len().max(1));
    for piece in pieces {
        tx.try_send(Ok(piece)).expect("room for it");
    }
    drop(tx);
    Arrivals {
        pieces: pieces_rx,
        pending: Vec::new(),
        at: 0,
    }
}

fn message() -> Vec<u8> {
    frame::encode(frame::CMD, 0x0001_8001, 0, &[0x08, 0x03, 0x10, 0x00])
}

#[tokio::test]
async fn a_body_in_its_own_read_is_joined_to_its_header() {
    // A head unit writes the eight-byte outer header and then the message
    // as two transfers, so two reads. Where one read ends must not matter.
    let message = message();
    let mut reader = fed(vec![
        frame::outer_head(frame::CMD, message.len()).to_vec(),
        message.clone(),
    ]);

    let chunk = frame::read_chunk(&mut reader)
        .await
        .unwrap()
        .expect("a chunk");
    assert_eq!(chunk.channel, frame::CMD);
    assert_eq!(chunk.body, message);
}

#[tokio::test]
async fn a_header_is_taken_out_of_a_read_that_carries_more() {
    // The other half: whatever a read brought in and the caller did not
    // want stays for the read after it, rather than being dropped.
    let message = message();
    let mut both = frame::outer_head(frame::CMD, message.len()).to_vec();
    both.extend_from_slice(&message);
    let mut reader = fed(vec![both]);

    let chunk = frame::read_chunk(&mut reader)
        .await
        .unwrap()
        .expect("a chunk");
    assert_eq!(chunk.channel, frame::CMD);
    assert_eq!(chunk.body, message);
}

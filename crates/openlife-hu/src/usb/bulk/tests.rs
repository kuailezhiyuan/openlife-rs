use super::*;
use openlife_proto::transport::Receiver;
use std::sync::Mutex;

fn command(size: usize) -> Chunk {
    Chunk {
        channel: frame::CMD,
        body: frame::encode(frame::CMD, 0x18001, 0, &vec![7; size]),
    }
}

#[tokio::test]
async fn split_header_coalesced_frames_and_disconnect() {
    let chunk = command(5);
    let mut wire = Vec::new();
    for _ in 0..2 {
        frame::write_chunk(&mut wire, chunk.channel, &chunk.body)
            .await
            .unwrap();
    }
    let rest = wire.split_off(3);
    let mut parts = [
        Ok(wire),
        Err(rusb::Error::Timeout),
        Ok(Vec::new()),
        Ok(rest),
    ]
    .into_iter();
    let read = move |buf: &mut [u8]| {
        assert_eq!(buf.len(), 65536);
        let part = parts.next().ok_or(rusb::Error::NoDevice)??;
        buf[..part.len()].copy_from_slice(&part);
        Ok(part.len())
    };
    let (mut rx, _tx) = Bulk(read, |_: &[u8]| unreachable!()).split();
    for _ in 0..2 {
        let received = rx.recv().await.unwrap().unwrap();
        assert_eq!(received.channel, chunk.channel);
        assert_eq!(received.body, chunk.body);
    }
    assert_eq!(
        rx.recv()
            .await
            .unwrap_err()
            .get_ref()
            .unwrap()
            .downcast_ref::<rusb::Error>(),
        Some(&rusb::Error::NoDevice)
    );
}

#[tokio::test]
async fn confirms_all_short_writes_and_stops_after_failure() {
    let chunk = command(40000);
    let mut expected = Vec::new();
    frame::write_chunk(&mut expected, chunk.channel, &chunk.body)
        .await
        .unwrap();
    let total = expected.len();
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = written.clone();
    let write = move |bytes: &[u8]| {
        assert!(bytes.len() <= 16384);
        let mut sink = sink.lock().unwrap();
        if sink.len() == total {
            return Ok(0);
        }
        let n = bytes.len().min(4000);
        sink.extend_from_slice(&bytes[..n]);
        Ok(n)
    };
    let (_rx, mut tx) = Bulk(|_: &mut [u8]| Err(rusb::Error::NoDevice), write).split();
    tx.send_confirmed(chunk).await.unwrap();
    assert_eq!(*written.lock().unwrap(), expected);
    assert_eq!(
        tx.send_confirmed(command(1)).await.unwrap_err().kind(),
        io::ErrorKind::WriteZero
    );
    assert_eq!(
        tx.send(command(1)).await.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}
